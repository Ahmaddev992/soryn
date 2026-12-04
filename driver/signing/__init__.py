"""SORYN attestation-signing pipeline (stage-4 D4.3).

Executable package; modules import siblings by bare name so the CLI can run
directly (`python3 driver/signing/cli.py ...`). Tests run the same way via
`tests.py` (see that file's header) and in CI (`soryn-signing-dryrun` job).
"""

from cli import main

__all__ = ["main"]
