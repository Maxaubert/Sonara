---
name: sonara-cmd-start
description: Start Sonara (installs its runtime if needed; clears a previous stop)
---

Run the Sonara start command from the plugin root (three directories above the folder of this `SKILL.md`):

- On Windows (PowerShell/cmd): `& "<plugin_root>\bin\sonara.cmd" start`
- On macOS/Linux: `PLUGIN_ROOT="<plugin_root>" "<plugin_root>/bin/sonara" start`

It installs Sonara's runtime if it is missing (a one-time download of about 15 MB from the GitHub release), clears a previous stop (`sonara stop` and uninstall keep Sonara off until `start`), and starts the speech runtime.

Print the command's output to the user verbatim. If the command errors, report the error briefly.
