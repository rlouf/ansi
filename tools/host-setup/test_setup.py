"""No root, KVM, network, installed model or existing profile needed."""

import os
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).parent / "src"))
import ansi_host_setup as setup


class HostTests(unittest.TestCase):
    def test_action_requires_approval(self):
        with (
            patch.object(sys, "platform", "darwin"),
            patch.object(setup, "vfkit", return_value=None),
            patch("shutil.which", return_value="/usr/bin/brew"),
            patch("subprocess.run") as run,
        ):
            (action,) = setup.vm_plan()
            self.assertFalse(action.apply(lambda _: False))
            run.assert_not_called()
            run.return_value.returncode = 0
            self.assertTrue(action.apply(lambda _: True))
            run.assert_called_once_with(
                ["/usr/bin/brew", "install", "vfkit"], check=False
            )

    def test_runtime_uses_pinned_installer_and_rechecks(self):
        verify = Mock(side_effect=[ValueError(), ValueError(), None, None])
        install = Mock(return_value=Path("/example/bin/ansi"))
        with patch.dict(os.environ, PATH="/old"):

            def run(consent):
                return setup.ensure_runtime(
                    "1.2.3",
                    verify=verify,
                    install=install,
                    destination="/example",
                    confirm=lambda _: consent,
                )

            self.assertFalse(run(False))
            install.assert_not_called()
            self.assertTrue(run(True))
            self.assertEqual(os.environ["PATH"], "/example/bin:/old")
            self.assertTrue(run(True))
            install.assert_called_once()
            self.assertEqual(verify.call_count, 4)

    def test_no_kvm_repair_if_no_device(self):
        with (
            patch.object(sys, "platform", "linux"),
            patch.object(Path, "is_char_device", return_value=False),
        ):
            self.assertEqual(list(setup.vm_plan()), [])
            self.assertFalse(setup.needs_kvm_group())

    def test_check_never_probes_or_exposes_model(self):
        profiles = [{"name": "local", "default": True, "auth": {"ready": True}}]
        run = Mock(side_effect=[profiles, profiles, {"ok": False}])
        self.assertEqual(setup.model(run=run), "local")
        self.assertEqual(run.call_count, 1)
        with self.assertRaisesRegex(ValueError, "quota"):
            setup.model(True, run)
        self.assertEqual(run.call_args.args[2], "doctor")

    def test_initialization_has_private_home_and_no_inherited_credentials(self):
        def fake(*args, env, cwd, **kwargs):
            self.assertIn("--no-verify", args)
            self.assertIn("--api-key-env=OPENAI_API_KEY", args)
            self.assertEqual(set(env), {"HOME", "PATH"})
            self.assertEqual(cwd, env["HOME"])
            folder = Path(cwd) / ".ansi"
            folder.mkdir()
            (folder / "models.toml").write_text("profile")

        self.assertEqual(
            setup.new_profile("openai", "example", fake), ("OPENAI_API_KEY", "profile")
        )


if __name__ == "__main__":
    unittest.main()
