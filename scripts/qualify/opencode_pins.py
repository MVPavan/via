"""Reviewed OpenCode pins the qualification runner can qualify (vendor packet §13).

Each pin binds one exact version to its official npm archive anchors (checked
before the archive is fetched or decompressed), its binary SHA-256 (checked after
extraction) and its served OpenAPI SHA-256 (E7, checked before version-specific
routes are interpreted). A version without a reviewed pin cannot be selected.
"""
from dataclasses import dataclass


@dataclass(frozen=True)
class Pin:
    version: str
    binary_sha256: str
    npm_sha512: str
    npm_unpacked_size: int
    openapi_sha256: str

    @property
    def npm_url(self):
        return ("https://registry.npmjs.org/@opencode/cli-linux-x64/-/cli-linux-x64-"
                + self.version + ".tgz")


PINS = {pin.version: pin for pin in (
    Pin(version="2.0.22",
        binary_sha256="32cf5aa0a69a650e36277e3315d189835ddc79fb9aa1d0aef5025be5af5ad122",
        npm_sha512=("DlV1qgEDDnVqpTWMPqv7tCHCcXodzZBFaMcxjsiYdY6E5gHH2Q68JfasVksyQ1n"
                    "u6m1887WQKGhOsepE+oKyYw=="),
        npm_unpacked_size=204482252,
        openapi_sha256="540fdf565da27de9df69b6c3864582344e74ac4ffa225c283b289481d215d241"),
    # via-w4a: registry integrity/size of @opencode/cli-linux-x64@2.2.5; the binary
    # hash equals an independently installed 2.2.5; E7 from an isolated serve probe.
    Pin(version="2.2.5",
        binary_sha256="8d060e1d2fbb9bb44cf09ae6ed1f3f6a7cff070b5227e2f90970132b23a92050",
        npm_sha512=("BkHAfTqNsg/qphyHNrnH+DGkOxZsGjamNpM5DvwoEvz7ZAPNw8mEbMXGTCDOAH+/"
                    "+40Eqeie6KNZBZZQwPCjaA=="),
        npm_unpacked_size=252713371,
        openapi_sha256="f5c4571bf7e9afc22a440875a746f593f988c4c31bf824f602601c04b20e6c8e"),
)}
DEFAULT = "2.0.22"
ACTIVE = PINS[DEFAULT]


def select(version):
    """Make `version`'s reviewed pin the run's pin; unknown versions are refused."""
    global ACTIVE
    if version not in PINS:
        raise ValueError("no reviewed OpenCode pin for " + repr(version))
    ACTIVE = PINS[version]
    import opencode_safety as safety
    safety.PINNED_SHA256 = ACTIVE.binary_sha256
    safety.NPM_URL = ACTIVE.npm_url
    safety.NPM_SHA512 = ACTIVE.npm_sha512
    safety.NPM_UNPACKED_SIZE = ACTIVE.npm_unpacked_size
    return ACTIVE
