---
name: sonara-cmd-settings
description: Open the Sonara settings page in the browser
---

Run the Sonara settings command from the plugin root (three directories above the folder of this `SKILL.md`):

- On Windows (PowerShell/cmd): `& "<plugin_root>\bin\sonara.cmd" settings`
- On macOS/Linux: `PLUGIN_ROOT="<plugin_root>" "<plugin_root>/bin/sonara" settings`

It installs and starts Sonara's runtime if needed, then opens the local settings page (voice, speed, summary mode, sessions, audio, hotkeys) in the user's default browser. Tell the user the page is open. Only when no browser could open it does it print the address; do not repeat that address because it carries a private token.
