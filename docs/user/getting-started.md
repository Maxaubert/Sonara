# Getting started

Install Sonara, hear your first reply and learn what to expect in the first five minutes, then how to update and uninstall it.

## Requirements

| Need | Detail |
|---|---|
| Windows | 10 or 11, x64 |
| or macOS | 14 (Sonoma) or later, on Apple silicon (M1 or newer). Intel Macs are not supported yet |
| Claude Code | With plugin support. On Windows it needs Git for Windows, and Sonara's hooks run through its Git Bash. On macOS the system's own `bash` runs them: nothing to install |
| Internet | Only on first use, for two one-time downloads (below) |
| Not needed | Python, an installer, administrator rights |

## Install

In Claude Code:

```
/plugin marketplace add Maxaubert/Sonara
/plugin install sonara@sonara
```

Then **restart Claude Code**. There is no setup step.

## What happens on first use

The first hook of the new session sees that the runtime is missing and installs it in the background. Claude Code is not held up.

| Step | What | Where |
|---|---|---|
| 1 | Downloads `sonara-runtime-win-x64-<version>.zip` (about 15 MB) and `SHA256SUMS` from the matching [GitHub release](https://github.com/Maxaubert/Sonara/releases), checks the zip's SHA-256, unpacks it | `%LOCALAPPDATA%\Sonara\runtime\<version>\` |
| 2 | Starts the runtime (`sonarad.exe`). It arms the hotkeys, then downloads the Kokoro voice model (about 350 MB, once, checked against pinned hashes) | `%LOCALAPPDATA%\Sonara\models\` |

Until the model is ready, a Windows voice reads. The voice switches to Kokoro by itself when the download ends.

**The first prompt after installing may stay silent.** The first hook only starts the install and returns at once, so the next event is the first one that speaks, usually a few seconds later.

Offline or blocked downloads: the hooks stay silent and try again after 5 minutes. Run `/sonara:start` to try at once.

## On macOS

Install the same way, with the same two commands. What differs:

| | macOS |
|---|---|
| Download | `sonara-runtime-macos-arm64-<version>.tar.gz` from the same release, checked against the same `SHA256SUMS` |
| Where | `~/Library/Application Support/Sonara/runtime/<version>/` (programs `sonarad`, `sonara-hook`, `sonara`), the model and your settings next to it in `~/Library/Application Support/Sonara/` |
| Signature | The programs are signed with Sonara's Developer ID and notarized by Apple. The install checks that every signature verifies and was made with an Apple-issued Developer ID certificate (`codesign --verify --strict -R`), and installs nothing otherwise. It does not yet pin Sonara's own team ID. The log is `~/Library/Application Support/Sonara/logs/bootstrap.log` |
| Voice while Kokoro downloads | The macOS voices (the `say` voices), not the Windows ones |
| Hotkeys | **Ctrl+Option**+Up, Down, M, P (Option is the Alt key). VoiceOver uses Ctrl+Option too: if you use VoiceOver, rebind them with Cmd ([hotkeys.md](hotkeys.md#on-macos)) |
| Permission prompts | No Accessibility or Input Monitoring prompt: the hotkeys are registered with the system. With *Pause* (the default), macOS asks once per app, the first time Sonara pauses it, whether Sonara may control **Music** or **Spotify** (an Automation prompt). Allow it, or Sonara leaves that app playing. Browsers and other Now Playing apps ask nothing. You can change it later in System Settings, Privacy & Security, Automation |
| Other apps' audio | Pause reaches Music and Spotify, and the app shown in Now Playing (Control Center): a YouTube video in Chrome or Safari, Podcasts, VLC and others. Only that one app, only while it plays, and only that title is resumed (after a failed resume or a crash Sonara resumes whatever that app has paused). Now Playing needs no permission. **Duck is not available on macOS**: macOS has no per-app volume, so a saved Duck pauses instead ([settings.md](settings.md)) |
| First steps | The table below holds, with Ctrl+Option in place of Ctrl+Alt and the macOS voices in place of a Windows voice |

## Antigravity CLI

Sonara also has a plugin for the Antigravity CLI (`agy`). It uses the same runtime, settings and
hotkeys. Get the repository and install its folder:

```
git clone --depth 1 https://github.com/Maxaubert/Sonara
agy plugin install ./Sonara
```

Then restart `agy`. The first hook installs the runtime as described above, or uses the one already there.

| | Antigravity CLI |
|---|---|
| What is read | The reply once the agent is done, and the agent's questions with their options. Permission prompts are not read: Antigravity's own prompts stay as they are |
| Commands | Ask the agent for them: the plugin adds the skills `sonara-cmd-start`, `sonara-cmd-doctor`, `sonara-cmd-settings` and `sonara-cmd-uninstall` in place of the `/sonara:` commands |
| Update | `git -C Sonara pull`, then `agy plugin install ./Sonara` again |
| Remove | Uninstall Sonara as below, then `agy plugin uninstall sonara` |
| Privacy | Antigravity does not send the reply to plugins, so the hook reads it from the end of the session's transcript ([PRIVACY.md](../../PRIVACY.md#what-sonara-processes)) |

## Codex CLI

Sonara also has a plugin for the Codex CLI (`codex`). It uses the same runtime, settings and hotkeys:

```
codex plugin marketplace add Maxaubert/Sonara
codex plugin add sonara@sonara
```

Then start `codex`. It asks once whether you trust Sonara's hooks, and again after an update that
changes them: until you say yes, Sonara stays silent there.

| | Codex CLI |
|---|---|
| What is read | The reply once the agent is done, a proposed plan, the agent's questions with their options and the text before them, and approvals (not those Codex's automatic reviewer decides) |
| What stays silent | `codex exec`, the Codex desktop app and helper agents. An approval a helper agent needs is read, because only you can give it |
| Commands | Ask the agent for them: the plugin adds the skills `sonara-cmd-start`, `sonara-cmd-doctor`, `sonara-cmd-settings` and `sonara-cmd-uninstall` |
| Remove | Uninstall Sonara as below, then `codex plugin remove sonara@sonara` |
| Privacy | The hook reads the text before a question, plans and who drives the session from Codex's session file ([PRIVACY.md](../../PRIVACY.md#what-sonara-processes)) |

## Your first 5 minutes

| When | Do this | You should |
|---|---|---|
| 0:00 | Restart Claude Code after installing | |
| 0:30 | Send any prompt | Hear nothing yet, or a Windows voice. The runtime is installing |
| 1:00 | Send another prompt | Hear Claude's reply once the turn is done |
| 1:30 | Run `/sonara:doctor` | See one row per check. A `[INFO]` engine row shows the voice download progress, for example `105 of 354 MB` |
| 2:00 | Press **Ctrl+Alt+M** while it reads | Hear "Muted." Tap again for "Unmuted.", or hold it for "Super muted." |
| 2:30 | Tap **Ctrl+Alt+Up** or **Ctrl+Alt+Down** while it reads | Go back or on one section, with a short tick |
| 3:00 | When Claude asks a question or a permission, listen for the chime | Hear the chime at once, then the question and its options. Press the option's **number** in Claude Code to answer |
| 4:00 | Run `/sonara:settings` | Your browser opens the settings page. Try the voice preview and the speaking rate |

Hotkeys are covered in [hotkeys.md](hotkeys.md), every setting in [settings.md](settings.md).

## What to expect

| Behaviour | Default |
|---|---|
| Voice | Kokoro `af_sarah` at 250 words per minute |
| When a reply is read | After Claude finishes the turn, not while it writes |
| Code blocks and tool announcements | Skipped (detail *Default*) |
| Questions and permission prompts | Read in full, after the text that explains them, with a chime the moment they appear |
| Several sessions | Every session's latest reply is read, one after another |
| Other apps' audio | Media is paused while Sonara speaks, then resumed |
| Summaries | Off |
| Newest message | Sonara reads the latest message. A new prompt drops the old reply |

Every default is changeable. See [settings.md](settings.md).

## Check that it works

`/sonara:doctor` prints one row per check:

| Status | Meaning |
|---|---|
| `[ OK ]` | Fine |
| `[INFO]` | Worth knowing, for example the voice model still downloading |
| `[WARN]` | Worth fixing |
| `[FAIL]` | Broken install, or the runtime cannot start |

The rows are explained in [troubleshooting.md](troubleshooting.md).

## Start, stop and the command line

| Slash command | What it does |
|---|---|
| `/sonara:start` | Starts Sonara, installs the runtime if needed, and clears a previous stop |
| `/sonara:doctor` | Checks the runtime, the voice engine and its download, voices, hotkeys, audio mode and hooks |
| `/sonara:settings` | Opens the settings page in your browser |
| `/sonara:uninstall` | Removes Sonara, keeping what you choose |

The same commands run from Git Bash as `bash "<plugin folder>/bin/sonara" <command>`. Two more exist there: `stop` (Sonara stays off, and the hooks do not start it, until `start`) and `version`.

## Update

1. Update the plugin: `/plugin update sonara@sonara`.
2. Restart Claude Code.
3. The next hook sees the plugin needs a newer runtime, installs it the same way as the first time, replaces the running runtime and removes the old version folder.

Your settings stay. `/sonara:doctor` shows the running version in its `version` and `runtime` rows. If its `hooks` row warns that the plugin needs a different runtime than the one running, start a new Claude Code session.

## Uninstall

1. Run `/sonara:uninstall`. Claude asks what to keep.
2. Remove the plugin: `/plugin uninstall sonara@sonara`.

**What `--keep` does.** The command behind it is `sonara uninstall --keep <list>`. The list is any of the words below, comma separated, or `none`. With no `--keep` on the command line the default is `settings`.

| Keep word | What stays |
|---|---|
| `settings` | `config.json`, `keymap.json`, `session_prefs.json`, `engines.json`, the `earcons\` folder of your own chimes, and the added engines' keys in Windows Credential Manager (on macOS the Keychain) |
| `models` | `models\`, the Kokoro voice model (about 350 MB) |
| `logs` | `logs\` |
| `none` | Nothing is kept |

Whatever is not kept is removed: the runtime folder (`%LOCALAPPDATA%\Sonara\runtime`), `runtime.json`, `state\`, and the files above that you did not keep. Files in the folder that Sonara did not make are listed and left in place.

Before removing anything, Sonara stops and restores other apps' audio. If it cannot stop, nothing is removed. Afterwards Sonara stays off: the hooks do nothing until you run `/sonara:start`.

To remove what you kept, delete `%LOCALAPPDATA%\Sonara` (on macOS `~/Library/Application Support/Sonara`) yourself. [PRIVACY.md](../../PRIVACY.md) lists every file in it. Setting `SONARA_HOME` moves this folder.

## See also

- [Hotkeys](hotkeys.md)
- [Settings reference](settings.md)
- [Reading and code](reading-and-code.md)
- [Answering prompts](answering-prompts.md)
- [Voices and engines](voices-and-engines.md)
- [Troubleshooting](troubleshooting.md)
- [FAQ](faq.md)
- [Privacy and every file Sonara keeps](../../PRIVACY.md)
