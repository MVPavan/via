"""Reviewed version pins select every version-bound runner check together (§13, via-w4a)."""
import contextlib
import io
import unittest
import unittest.mock

import opencode
import opencode_pins as pins
import opencode_safety as safety


@contextlib.contextmanager
def selected(version):
    """Select a pin for one test and restore the previous pin afterwards."""
    previous = pins.ACTIVE.version
    try:
        yield opencode.select_pin(version)
    finally:
        opencode.select_pin(previous)


class PinTests(unittest.TestCase):
    def test_default_is_the_original_2_0_22_pin(self):
        self.assertEqual(pins.DEFAULT, "2.0.22")
        pin = pins.PINS["2.0.22"]
        self.assertEqual(pin.binary_sha256,
                         "32cf5aa0a69a650e36277e3315d189835ddc79fb9aa1d0aef5025be5af5ad122")
        self.assertEqual(pin.npm_unpacked_size, 204482252)
        self.assertEqual(pin.npm_url,
                         "https://registry.npmjs.org/@opencode/cli-linux-x64/-/cli-linux-x64-2.0.22.tgz")

    def test_selection_moves_every_bound_value(self):
        with selected("2.2.5") as pin:
            self.assertEqual((opencode.VERSION, opencode.E7_SHA256), (pin.version, pin.openapi_sha256))
            self.assertEqual(pins.ACTIVE, pin)
            self.assertEqual((safety.PINNED_SHA256, safety.NPM_SHA512, safety.NPM_UNPACKED_SIZE,
                              safety.NPM_URL),
                             (pin.binary_sha256, pin.npm_sha512, pin.npm_unpacked_size, pin.npm_url))
            self.assertTrue(safety.NPM_URL.endswith("cli-linux-x64-2.2.5.tgz"))
        self.assertEqual((opencode.VERSION, safety.PINNED_SHA256),
                         ("2.0.22", pins.PINS["2.0.22"].binary_sha256))

    def test_self_tests_restore_the_run_pin(self):
        with selected("2.2.5"):
            with unittest.mock.patch.object(opencode, "_self_test", return_value=([], 0)) as run:
                run.side_effect = lambda: (self.assertEqual(pins.ACTIVE.version, pins.DEFAULT), ([], 0))[1]
                self.assertEqual(opencode.self_test(), ([], 0))
            self.assertEqual((pins.ACTIVE.version, opencode.VERSION), ("2.2.5", "2.2.5"))

    def test_unreviewed_versions_are_refused(self):
        for version in ("2.2.6", "2.1.0", "", "latest"):
            with self.assertRaises(ValueError):
                pins.select(version)
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            opencode.arguments(["--live", "--via", "a", "--via-failpoints", "b", "--evidence",
                                "scratchpad/x", "--acquire", "--opencode-version", "2.2.6"])

    def test_extraction_checks_the_selected_pin(self):
        with selected("2.2.5"):
            with self.assertRaises(safety.Blocked):
                safety.extract_pinned_npm(b"x", "unused", integrity=pins.PINS["2.0.22"].npm_sha512,
                                          unpacked_size=pins.PINS["2.0.22"].npm_unpacked_size)


if __name__ == "__main__":
    unittest.main()
