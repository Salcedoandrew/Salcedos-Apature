#!/usr/bin/env python3
"""Guard the workflow secret rules, so they cannot quietly regress:

- No checkout persists its token into .git/config, where any build script
  or dependency proc-macro the job runs could read it back.
- In the release workflow, secret values reach only the step that uses
  them (step-level env, indented under a step), never the whole job.
  Job-level env may carry booleans about secrets, not the secrets.
- The CI signing keychain never uses a fixed, published password.
- The notary app password is passed by environment reference, not argv.

Text checks on purpose: the rules are about where lines sit, and this
runs anywhere python3 does, with no YAML dependency.
"""

import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
WORKFLOWS = sorted((ROOT / ".github" / "workflows").glob("*.yml"))
failures = []


def check(condition, message):
    if not condition:
        failures.append(message)


for path in WORKFLOWS:
    lines = path.read_text().splitlines()
    for i, line in enumerate(lines):
        if "actions/checkout@" in line:
            window = lines[i : i + 6]
            check(
                any("persist-credentials: false" in w for w in window),
                f"{path.name}:{i + 1}: checkout must set persist-credentials: false",
            )
        check(
            "create-keychain -p ci" not in line and "-k ci " not in line,
            f"{path.name}:{i + 1}: fixed CI keychain password",
        )
        check(
            '--password "$APP_PASSWORD"' not in line,
            f"{path.name}:{i + 1}: notary password must use @env:, not argv",
        )

release = ROOT / ".github" / "workflows" / "release.yml"
for i, line in enumerate(release.read_text().splitlines()):
    if "secrets." in line:
        indent = len(line) - len(line.lstrip())
        # Step-level env/with values sit at 10 spaces; job-level env at 6.
        # The audit action's token is a step input, also at 10.
        boolean_only = "!= ''" in line
        check(
            indent >= 10 or boolean_only,
            f"release.yml:{i + 1}: secret value outside a step: {line.strip()}",
        )

if failures:
    print("workflow secret rules broken:")
    for failure in failures:
        print(f"  {failure}")
    sys.exit(1)
print("workflow secret rules ok")
