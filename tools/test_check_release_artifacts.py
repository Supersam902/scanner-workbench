"""Tests for the pre-publication release artifact gate."""

from pathlib import Path
import io
import sys
import tarfile
import tempfile
import unittest
import zipfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_release_artifacts import ArtifactError, scan_directory, scan_payload


class ReleaseArtifactTests(unittest.TestCase):
    def test_plain_binary_is_accepted(self):
        scan_payload("dashboard", b"ELF\x00ordinary compiled application")

    def test_scanner_archive_paths_are_rejected_without_echoing(self):
        for archive, member, path, encoding in [
            ("app.zip", "Scanner-Workbench/scanner-workbench.exe", "C:/Users/", "utf8"),
            ("app.nupkg", "lib/app/SCANNER-WORKBENCH.EXE", "D:\\a\\", "utf-16le"),
            ("app.zip", "bin\\scanner-workstation.exe", "c:\\USERS\\", "utf-16le"),
        ]:
            with self.subTest(archive=archive, member=member):
                buf = io.BytesIO()
                with zipfile.ZipFile(buf, "w", zipfile.ZIP_DEFLATED) as z:
                    z.writestr(member, b"x" + (path + "private-fixture/src").encode(encoding))
                with self.assertRaisesRegex(ArtifactError, "build path") as caught:
                    scan_payload(archive, buf.getvalue())
                self.assertNotIn("private-fixture", str(caught.exception))

    def test_remaps_and_vendor_paths_are_allowed_but_vendor_secrets_are_rejected(self):
        scan_payload("scanner-workbench.exe", b"/scanner/src/main.rs /cargo/registry/src/")
        scan_payload("lib/app/Squirrel.exe", b"C:/Users/" + b"vendor/src")
        with self.assertRaisesRegex(ArtifactError, "credential-like"):
            scan_payload("lib/app/Squirrel.exe", b"github_pat_" + b"B" * 32)

    def test_damaged_zip_or_package_cannot_bypass_inspection(self):
        for name in ("app.zip", "app.nupkg"):
            with self.assertRaisesRegex(ArtifactError, "invalid ZIP"):
                scan_payload(name, b"truncated")

    def test_private_key_is_rejected(self):
        with self.assertRaisesRegex(ArtifactError, "credential-like data"):
            scan_payload("dashboard", b"-----BEGIN OPENSSH PRIVATE KEY-----")

    def test_token_assignment_is_rejected_without_echoing_value(self):
        with self.assertRaises(ArtifactError) as raised:
            scan_payload("dashboard", b"api_token=secret-value-which-must-not-echo")
        self.assertNotIn("secret-value", str(raised.exception))

    def test_credential_in_zip_member_is_rejected(self):
        with tempfile.TemporaryDirectory() as temporary:
            archive_path = Path(temporary) / "dashboard.zip"
            with zipfile.ZipFile(archive_path, "w") as archive:
                archive.writestr("bin/dashboard.exe", b"ordinary")
                archive.writestr("config/.env", b"not allowed")
            with self.assertRaisesRegex(ArtifactError, "private configuration"):
                scan_directory(Path(temporary))

    def test_credential_bytes_in_zip_member_are_rejected(self):
        output = io.BytesIO()
        with zipfile.ZipFile(output, "w") as archive:
            archive.writestr("dashboard", b"github_pat_" + b"A" * 30)
        with self.assertRaisesRegex(ArtifactError, "credential-like data"):
            scan_payload("bundle.zip", output.getvalue())

    def test_private_config_in_tar_member_is_rejected(self):
        output = io.BytesIO()
        with tarfile.open(fileobj=output, mode="w:gz") as archive:
            contents = b"restricted"
            info = tarfile.TarInfo("private/local_config.h")
            info.size = len(contents)
            archive.addfile(info, io.BytesIO(contents))
        with self.assertRaisesRegex(ArtifactError, "private configuration"):
            scan_payload("bundle.tar.gz", output.getvalue())


if __name__ == "__main__":
    unittest.main()
