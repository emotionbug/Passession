"""Repository tasks that do not need a Rust build. Run from the checkout root.

  python3 xtask release version [--mode MODE | --set VERSION] [--print]
  python3 xtask release notes [--tag TAG] [--output FILE] [--publish [--create-if-missing]]
  python3 xtask release fdroid [--version VERSION] [--locale LOCALE] [--check]
  python3 xtask maintenance acp-catalog [--no-network] [--json] [--fail-on-drift] [--update]

For native builds, package verification and runtime diagnostics, run cargo xtask --help.
"""

import subprocess
import sys


def main(args: list[str]) -> None:
    match args:
        case [] | ["-h" | "--help" | "help"]:
            print(__doc__, end="")
        case ["release", "notes" | "version" | "fdroid", *_]:
            import metadata

            metadata.run(args[1:])
        case ["maintenance", "acp-catalog", *options]:
            import catalog

            catalog.run(options)
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    try:
        main(sys.argv[1:])
    except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError) as exc:
        sys.exit(f"error: {exc}")
