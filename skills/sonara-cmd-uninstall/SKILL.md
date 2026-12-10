---
name: sonara-cmd-uninstall
description: Uninstall Sonara (stops it; removes its runtime and files, keeping what you choose)
---

First ask the user (multiple choice, all optional) what to keep:

- **Settings**: voice, speed, hotkeys, session names and custom chimes (`settings`)
- **Voice model**: the downloaded Kokoro voice model, about 350 MB (`models`)
- **Logs** (`logs`)

Then run the Sonara uninstall command from the plugin root (two directories above this `SKILL.md`), passing the chosen items comma-separated (or `none` when keeping nothing):

- On Windows (PowerShell/cmd): `& "<plugin_root>\bin\sonara.cmd" uninstall --keep <items>`
- On macOS/Linux: `"<plugin_root>/bin/sonara" uninstall --keep <items>`

Print the command's output to the user verbatim. Then tell the user the plugin itself can be removed with `agy plugin uninstall sonara`.
