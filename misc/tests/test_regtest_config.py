import os
import shlex
import subprocess
import tempfile
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
REGTEST_SCRIPT = REPO_ROOT / "misc" / "interactive_regtest_mprocs.sh"
SETUP_SCRIPT = REPO_ROOT / "misc" / "regtest_setup.sh"


def clean_env(extra: dict[str, str] | None = None) -> dict[str, str]:
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith("CDK_REGTEST_")
        and k not in {"CDK_MINTD_DATABASE", "CDK_MINTD_DATABASE_URL", "CDK_ITESTS_MINT_ADDR"}
    }
    if extra:
        env.update(extra)
    return env


def parse_print_config(stdout: str) -> dict[str, str]:
    result: dict[str, str] = {}
    for line in stdout.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        key, raw_val = line.split("=", 1)
        tokens = shlex.split(raw_val)
        result[key] = tokens[0] if tokens else ""
    return result


class RegtestConfigTests(unittest.TestCase):
    def run_print_config(
        self,
        args: list[str],
        env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            ["bash", str(REGTEST_SCRIPT), *args, "--print-config"],
            cwd=REPO_ROOT,
            env=clean_env(env),
            text=True,
            capture_output=True,
            check=False,
        )

    def test_defaults(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            # Pass an empty env file so any developer `.env.regtest` in repo root doesn't affect test
            empty_env = Path(tmp) / "empty.env"
            empty_env.write_text("", encoding="utf-8")

            proc = self.run_print_config(["--env-file", str(empty_env)])
            self.assertEqual(proc.returncode, 0, proc.stderr)
            cfg = parse_print_config(proc.stdout)

            self.assertEqual(cfg["CDK_REGTEST_DB"], "sqlite")
            self.assertEqual(cfg["CDK_REGTEST_HOST"], "127.0.0.1")
            self.assertEqual(cfg["CDK_REGTEST_MINTS"], "cln,lnd,ldk")
            self.assertEqual(cfg["CDK_REGTEST_CLN_MINT_PORT"], "8085")
            self.assertEqual(cfg["CDK_REGTEST_LND_MINT_PORT"], "8087")
            self.assertEqual(cfg["CDK_REGTEST_LDK_MINT_PORT"], "8089")
            self.assertEqual(cfg["CDK_REGTEST_KEEP_DATA"], "false")
            self.assertEqual(cfg["CDK_REGTEST_HEADLESS"], "false")
            self.assertEqual(cfg["CDK_REGTEST_BITCOIND_RPC_PORT"], "18443")

    def test_precedence_cli_over_env_over_envfile_over_defaults(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / "custom.env"
            env_file.write_text(
                "\n".join(
                    [
                        "# comment line",
                        "export CDK_REGTEST_HOST=10.0.0.1",
                        "CDK_REGTEST_CLN_MINT_PORT=9085 # inline comment",
                        "CDK_REGTEST_LND_MINT_PORT=9087",
                        'CDK_REGTEST_CLN_MNEMONIC="word1 word2 word3"',
                    ]
                )
                + "\n",
                encoding="utf-8",
            )

            proc = self.run_print_config(
                [
                    "--env-file",
                    str(env_file),
                    "--cln-port",
                    "9185",
                    "--headless",
                ],
                env={
                    "CDK_REGTEST_HOST": "10.0.0.2",
                    "CDK_REGTEST_CLN_MINT_PORT": "9099",
                },
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            cfg = parse_print_config(proc.stdout)

            # CLI flag beats shell env & .env file
            self.assertEqual(cfg["CDK_REGTEST_CLN_MINT_PORT"], "9185")
            self.assertEqual(cfg["CDK_REGTEST_HEADLESS"], "true")
            # Shell env beats .env file
            self.assertEqual(cfg["CDK_REGTEST_HOST"], "10.0.0.2")
            # .env file beats defaults
            self.assertEqual(cfg["CDK_REGTEST_LND_MINT_PORT"], "9087")
            self.assertEqual(cfg["CDK_REGTEST_CLN_MNEMONIC"], "word1 word2 word3")
            # Untouched field keeps default
            self.assertEqual(cfg["CDK_REGTEST_LDK_MINT_PORT"], "8089")

    def test_backward_compatible_positional_args(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            empty_env = Path(tmp) / "empty.env"
            empty_env.write_text("", encoding="utf-8")

            proc = self.run_print_config(
                [
                    "postgres",
                    "0.0.0.0",
                    "--env-file",
                    str(empty_env),
                    "--postgres-url",
                    "postgres://user:pass@localhost/cdk",
                ]
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            cfg = parse_print_config(proc.stdout)
            self.assertEqual(cfg["CDK_REGTEST_DB"], "postgres")
            self.assertEqual(cfg["CDK_REGTEST_HOST"], "0.0.0.0")
            self.assertEqual(
                cfg["CDK_REGTEST_CLN_POSTGRES_URL"], "postgres://user:pass@localhost/cdk"
            )

    def test_keep_data_smart_default_with_work_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            empty_env = Path(tmp) / "empty.env"
            empty_env.write_text("", encoding="utf-8")

            proc = self.run_print_config(
                ["--env-file", str(empty_env), "--work-dir", "/tmp/my-regtest"]
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            cfg = parse_print_config(proc.stdout)
            self.assertEqual(cfg["CDK_REGTEST_KEEP_DATA"], "true")

            proc_override = self.run_print_config(
                [
                    "--env-file",
                    str(empty_env),
                    "--work-dir",
                    "/tmp/my-regtest",
                    "--no-keep-data",
                ]
            )
            self.assertEqual(proc_override.returncode, 0, proc_override.stderr)
            cfg_override = parse_print_config(proc_override.stdout)
            self.assertEqual(cfg_override["CDK_REGTEST_KEEP_DATA"], "false")

    def test_validation_errors(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            empty_env = Path(tmp) / "empty.env"
            empty_env.write_text("", encoding="utf-8")

            # Missing env file
            proc = self.run_print_config(["--env-file", str(Path(tmp) / "missing.env")])
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Env file not found", proc.stderr)

            # Invalid DB
            proc = self.run_print_config(["--env-file", str(empty_env), "--db", "mysql"])
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Invalid CDK_REGTEST_DB", proc.stderr)

            # Postgres without URL
            proc = self.run_print_config(["--env-file", str(empty_env), "--db", "postgres"])
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("CDK_REGTEST_POSTGRES_URL", proc.stderr)

            # Invalid mint name
            proc = self.run_print_config(["--env-file", str(empty_env), "--mints", "cln,foo"])
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Invalid mint 'foo'", proc.stderr)

            # Port collision
            proc = self.run_print_config(
                ["--env-file", str(empty_env), "--cln-port", "8087", "--lnd-port", "8087"]
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Port collision on 8087", proc.stderr)

    def test_setup_defaults_and_reload(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_file = Path(tmp) / ".env.regtest"
            proc = subprocess.run(
                ["bash", str(SETUP_SCRIPT), "--defaults", "--output", str(out_file)],
                cwd=REPO_ROOT,
                env=clean_env(),
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(out_file.exists())

            # Verify generated file loads cleanly into interactive_regtest_mprocs.sh
            check_proc = self.run_print_config(["--env-file", str(out_file)])
            self.assertEqual(check_proc.returncode, 0, check_proc.stderr)
            cfg = parse_print_config(check_proc.stdout)
            self.assertEqual(cfg["CDK_REGTEST_DB"], "sqlite")
            self.assertEqual(cfg["CDK_REGTEST_CLN_MINT_PORT"], "8085")

            # Without --force, --defaults refuses to overwrite existing file
            proc_again = subprocess.run(
                ["bash", str(SETUP_SCRIPT), "--defaults", "--output", str(out_file)],
                cwd=REPO_ROOT,
                env=clean_env(),
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertNotEqual(proc_again.returncode, 0)

    def test_setup_interactive_round_trip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_file = Path(tmp) / "interactive.env"
            # Answers:
            # db=sqlite, host=0.0.0.0, mints=cln, cln_port=9085,
            # customize mnemonics=n, work_dir=/tmp/cdk-persist, keep_data=true,
            # state_file=/tmp/custom_state, headless=true, skip_build=true,
            # log_output=file, console_level=info, file_level=warn,
            # input_fee_ppk=100, bdk_num_confs=2, advanced_btc=n
            answers = "\n".join(
                [
                    "sqlite",
                    "0.0.0.0",
                    "cln",
                    "9085",
                    "n",
                    "/tmp/cdk-persist",
                    "true",
                    "/tmp/custom_state",
                    "true",
                    "true",
                    "file",
                    "info",
                    "warn",
                    "100",
                    "2",
                    "n",
                ]
            ) + "\n"

            proc = subprocess.run(
                ["bash", str(SETUP_SCRIPT), "--output", str(out_file)],
                cwd=REPO_ROOT,
                env=clean_env(),
                input=answers,
                text=True,
                capture_output=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

            check_proc = self.run_print_config(["--env-file", str(out_file)])
            self.assertEqual(check_proc.returncode, 0, check_proc.stderr)
            cfg = parse_print_config(check_proc.stdout)
            self.assertEqual(cfg["CDK_REGTEST_HOST"], "0.0.0.0")
            self.assertEqual(cfg["CDK_REGTEST_MINTS"], "cln")
            self.assertEqual(cfg["CDK_REGTEST_CLN_MINT_PORT"], "9085")
            self.assertEqual(cfg["CDK_REGTEST_WORK_DIR"], "/tmp/cdk-persist")
            self.assertEqual(cfg["CDK_REGTEST_KEEP_DATA"], "true")
            self.assertEqual(cfg["CDK_REGTEST_HEADLESS"], "true")
            self.assertEqual(cfg["CDK_REGTEST_SKIP_BUILD"], "true")
            self.assertEqual(cfg["CDK_REGTEST_LOG_OUTPUT"], "file")
            self.assertEqual(cfg["CDK_REGTEST_CONSOLE_LOG_LEVEL"], "info")
            self.assertEqual(cfg["CDK_REGTEST_FILE_LOG_LEVEL"], "warn")
            self.assertEqual(cfg["CDK_REGTEST_INPUT_FEE_PPK"], "100")
            self.assertEqual(cfg["CDK_REGTEST_BDK_NUM_CONFS"], "2")


if __name__ == "__main__":
    unittest.main()
