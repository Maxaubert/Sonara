---
name: sonara-cmd-doctor
description: Check Sonara (runtime, voice engine and model download, voices, hotkeys, audio mode, hooks)
---

Run the Sonara doctor command from the plugin root (three directories above the folder of this `SKILL.md`):

- On Windows (PowerShell/cmd): `& "<plugin_root>\bin\sonara.cmd" doctor`
- On macOS/Linux: `PLUGIN_ROOT="<plugin_root>" "<plugin_root>/bin/sonara" doctor`

It installs Sonara's runtime first if missing, then prints one row per check: `[ OK ]`, `[INFO]`, `[WARN]`, or `[FAIL]`.

Print the command's output to the user verbatim so they can see each row. Do not add commentary beyond the raw output, except one short line on how to fix a `[FAIL]` or `[WARN]` row when the row itself says how.
