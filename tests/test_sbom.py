import tempfile
import unittest
from pathlib import Path

from scripts import sbom


class ReleaseInventoryTest(unittest.TestCase):
    def test_locked_target_includes_transitive_notices_and_separates_build_tools(self):
        _, components, notices = sbom.inventory("aarch64-apple-darwin")
        runtime = {c["name"] for c in components if c["scope"] == "required"}
        self.assertIn("webpki-roots", runtime)
        self.assertNotIn("clap_derive", runtime)
        self.assertNotIn("cc", runtime)
        self.assertNotIn("ring", {c["name"] for c in components})
        versions = {c["version"] for c in components if c["name"] == "untrusted"}
        self.assertEqual(versions, {"0.7.1", "0.9.0"})

        text = "\n".join(notices)
        self.assertIn("Community Data License Agreement", text)
        self.assertIn("the fiat-crypto authors", text)
        self.assertIn("Isis Agora Lovecruft", text)
        self.assertIn("UNICODE LICENSE V3", text.upper())

    def test_license_review_applies_to_the_entire_expression(self):
        self.assertEqual(sbom.license_expression("MIT/Apache-2.0"), "MIT OR Apache-2.0")
        for expression in (None, "MIT AND GPL-3.0-only", "MIT AND ISC"):
            with self.subTest(expression=expression), self.assertRaises(ValueError):
                sbom.license_expression(expression)

    def test_notice_cannot_replace_a_missing_or_empty_license(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "NOTICE").write_text("See LICENSE.")
            with self.assertRaisesRegex(ValueError, "Missing"):
                sbom.license_texts(root)
            (root / "LICENSE").touch()
            with self.assertRaisesRegex(ValueError, "Empty"):
                sbom.license_texts(root)
