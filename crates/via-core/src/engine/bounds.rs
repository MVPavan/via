//! Ownership §4: a tree receipt's bound, checked against every governing
//! bound (each ancestor session's current bound and the root's ceiling).
//! The rules refuse, never clamp. Write roots are compared with symlinks
//! resolved, so [`check`] reads the filesystem and runs as an owned
//! blocking step.

use std::path::{Path, PathBuf};

use serde_json::json;
use via_adapters::{Bound, BoundMode};

use crate::ApiError;

/// One governing bound (§4): an ancestor session's latest accepted turn's
/// effective bound with the session's `cwd`, or the root's ceiling.
pub(super) struct Governing {
    /// The ancestor (`s_…` or `r_…`) a refusal names.
    pub(super) ancestor: String,
    /// Its bound; `None` (an absent bound, or no ceiling) is unrestricted.
    pub(super) bound: Option<Bound>,
    /// A session's `cwd`, a write root of its `workspace_write`; `None` for
    /// a ceiling, whose write roots are its `extra_write_dirs` only.
    pub(super) cwd: Option<PathBuf>,
}

/// The new receipt's own facts (§4): the bound its route plan freezes,
/// the session's `cwd` and whether it has `vendor_args`.
#[derive(Clone)]
pub(super) struct Child {
    /// The receipt's effective bound; `None` when the route states none.
    pub(super) bound: Option<Bound>,
    /// The session's `cwd`.
    pub(super) cwd: PathBuf,
    /// The session's `vendor_args` are not empty.
    pub(super) passthrough: bool,
}

/// A refusal (§3.12 `bound_exceeds_parent`): the dimension and the
/// governing node that refused.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Exceeded {
    /// `mode`, `network`, `write_roots`, `unstated` or `passthrough`.
    pub(super) dimension: &'static str,
    /// The refusing ancestor session or root.
    pub(super) ancestor: String,
}

impl Exceeded {
    /// C1's `bound_exceeds_parent`: `data: {field, dimension, ancestor}`;
    /// `field` is the request member at fault.
    pub(super) fn error(&self) -> ApiError {
        let field = if self.dimension == "passthrough" {
            "vendor_args"
        } else {
            "bound"
        };
        ApiError::bound_exceeds_parent(json!({
            "field": field,
            "dimension": self.dimension,
            "ancestor": self.ancestor,
        }))
    }
}

/// The first governing bound, nearest first, that `child` exceeds, if any.
pub(super) fn check(child: &Child, governing: &[Governing]) -> Option<Exceeded> {
    governing.iter().find_map(|governing| {
        exceeds(child, governing).map(|dimension| Exceeded {
            dimension,
            ancestor: governing.ancestor.clone(),
        })
    })
}

/// Unrestricted (§4): absent, or `full` with `network: true`.
fn unrestricted(bound: Option<&Bound>) -> bool {
    bound.is_none_or(|bound| bound.mode == BoundMode::Full && bound.network)
}

/// `read_only` < `workspace_write` < `full`.
fn rank(mode: BoundMode) -> u8 {
    match mode {
        BoundMode::ReadOnly => 0,
        BoundMode::WorkspaceWrite => 1,
        BoundMode::Full => 2,
    }
}

/// The dimension in which `child` exceeds one governing bound, in §4's
/// table order; nothing exceeds an unrestricted one.
fn exceeds(child: &Child, governing: &Governing) -> Option<&'static str> {
    let bound = governing.bound.as_ref();
    if unrestricted(bound) {
        return None;
    }
    let bound = bound?;
    let Some(own) = child.bound.as_ref() else {
        return Some("unstated");
    };
    if rank(own.mode) > rank(bound.mode) {
        return Some("mode");
    }
    if own.network && !bound.network {
        return Some("network");
    }
    if own.mode == BoundMode::WorkspaceWrite
        && bound.mode != BoundMode::Full
        && !roots_within(child, governing.cwd.as_deref(), &bound.extra_write_dirs)
    {
        return Some("write_roots");
    }
    if child.passthrough {
        return Some("passthrough");
    }
    None
}

/// Each of the child's write roots (its `cwd` and `extra_write_dirs`) lies
/// inside one of the governing write roots, both sides resolved now
/// (symlinks followed); equal paths count. A path that does not resolve
/// contains nothing and is contained by nothing.
fn roots_within(child: &Child, cwd: Option<&Path>, extra: &[PathBuf]) -> bool {
    let allowed: Vec<PathBuf> = cwd
        .into_iter()
        .chain(extra.iter().map(PathBuf::as_path))
        .filter_map(resolved)
        .collect();
    let own = child
        .bound
        .as_ref()
        .map_or(&[][..], |bound| &bound.extra_write_dirs[..]);
    std::iter::once(child.cwd.as_path())
        .chain(own.iter().map(PathBuf::as_path))
        .all(|root| {
            resolved(root).is_some_and(|root| allowed.iter().any(|dir| root.starts_with(dir)))
        })
}

/// An absolute path with every symlink resolved, if it exists.
fn resolved(path: &Path) -> Option<PathBuf> {
    path.is_absolute()
        .then(|| std::fs::canonicalize(path).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use via_adapters::{Bound, BoundMode};

    use super::{Child, Exceeded, Governing, check};

    fn bound(mode: BoundMode, network: bool, dirs: &[&PathBuf]) -> Bound {
        Bound {
            mode,
            extra_write_dirs: dirs.iter().map(|dir| (*dir).clone()).collect(),
            network,
        }
    }

    fn child(bound: Option<Bound>, cwd: &Path, passthrough: bool) -> Child {
        Child {
            bound,
            cwd: cwd.to_owned(),
            passthrough,
        }
    }

    fn session(ancestor: &str, bound: Option<Bound>, cwd: &Path) -> Governing {
        Governing {
            ancestor: ancestor.to_owned(),
            bound,
            cwd: Some(cwd.to_owned()),
        }
    }

    #[expect(clippy::unnecessary_wraps, reason = "compared with check's answer")]
    fn refused(dimension: &'static str, ancestor: &str) -> Option<Exceeded> {
        Some(Exceeded {
            dimension,
            ancestor: ancestor.to_owned(),
        })
    }

    /// Ownership §4's table, one dimension at a time, and the first
    /// refusing governing bound named, nearest first.
    #[test]
    fn each_dimension_refuses_and_names_the_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let inner = base.join("inner");
        let outside = base.join("outside");
        std::fs::create_dir(&inner).unwrap();
        std::fs::create_dir(&outside).unwrap();
        let link = inner.join("escape");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let full = bound(BoundMode::Full, true, &[]);
        let read_only = bound(BoundMode::ReadOnly, false, &[]);
        let write = bound(BoundMode::WorkspaceWrite, false, &[]);
        let open = session("s_p", Some(full.clone()), &base);
        let narrow = session("s_g", Some(read_only.clone()), &base);
        let workspace = session("s_w", Some(write.clone()), &inner);
        // Unrestricted ancestors admit everything, passthrough and an
        // absent bound included.
        for (governing, own) in [(&open, None), (&open, Some(full.clone()))] {
            let governing = [Governing {
                ancestor: governing.ancestor.clone(),
                bound: governing.bound.clone(),
                cwd: governing.cwd.clone(),
            }];
            assert_eq!(check(&child(own, &base, true), &governing), None);
        }
        let absent = Governing {
            ancestor: "r_x".to_owned(),
            bound: None,
            cwd: None,
        };
        assert_eq!(check(&child(None, &base, true), &[absent]), None);
        // Mode, network, unstated and passthrough, naming the refuser.
        let chain = [open, narrow];
        assert_eq!(
            check(&child(Some(full.clone()), &base, false), &chain),
            refused("mode", "s_g")
        );
        assert_eq!(
            check(&child(None, &base, false), &chain),
            refused("unstated", "s_g")
        );
        let networked = bound(BoundMode::ReadOnly, true, &[]);
        assert_eq!(
            check(&child(Some(networked), &base, false), &chain),
            refused("network", "s_g")
        );
        assert_eq!(
            check(&child(Some(read_only.clone()), &base, true), &chain),
            refused("passthrough", "s_g")
        );
        assert_eq!(check(&child(Some(read_only), &base, false), &chain), None);
        // Write roots: inside (equal paths count), outside, and a symlink
        // inside that escapes.
        let within = [workspace];
        assert_eq!(
            check(&child(Some(write.clone()), &inner, false), &within),
            None
        );
        let nested = bound(BoundMode::WorkspaceWrite, false, &[&inner]);
        assert_eq!(check(&child(Some(nested), &inner, false), &within), None);
        assert_eq!(
            check(&child(Some(write.clone()), &base, false), &within),
            refused("write_roots", "s_w")
        );
        let escape = bound(BoundMode::WorkspaceWrite, false, &[&link]);
        assert_eq!(
            check(&child(Some(escape), &inner, false), &within),
            refused("write_roots", "s_w")
        );
        // A ceiling's write roots are its `extra_write_dirs` only.
        let ceiling = Governing {
            ancestor: "r_c".to_owned(),
            bound: Some(bound(BoundMode::WorkspaceWrite, false, &[&inner])),
            cwd: None,
        };
        assert_eq!(
            check(&child(Some(write.clone()), &inner, false), &[ceiling]),
            None
        );
        let ceiling = Governing {
            ancestor: "r_c".to_owned(),
            bound: Some(bound(BoundMode::WorkspaceWrite, false, &[])),
            cwd: None,
        };
        assert_eq!(
            check(&child(Some(write), &inner, false), &[ceiling]),
            refused("write_roots", "r_c")
        );
    }
}
