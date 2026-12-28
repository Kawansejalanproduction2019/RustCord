# Voice Tags

An importable RustCord external plugin (plugin API v2). It puts the server
tag each person is wearing and how long they have been seen in the voice
channel beside their name in the voice list — the same chip and elapsed
label RustCord draws itself, supplied through the plugin API instead.

## Install

Voice Tags is bundled with RustCord: open **Rencord Plugins → Your
Plugins** and it is already there, off until you press **Enable**. The
folder here is its source and the importable copy; putting that folder in
RustCord's `plugins/` folder (next to `rencord.json`) yourself also works,
and your copy then wins over the bundled one. Either way, RustCord shows
the module's
SHA-256 and, beside it, what the plugin may do, in plain language. Confirm
only if both are what you expect. Like every external plugin, it turns off
on reload, logout, account switch and restart, and must be confirmed again.

Its two settings, **Show elapsed time** (where the join was seen) and
**Show server tag**, are
rendered by RustCord and saved with the rest of the plugin settings.
Turning elapsed time off hides the built-in label too, because the plugin
answers with an explicit `"label": null`. Disabling the plugin brings the
built-in chip and label back exactly as they were. If the plugin fails
three times RustCord disables it and the built-in behaviour takes over.

Elapsed time counts from when the person joined, where RustCord knows
the join: observed live, or observed in an earlier run and confirmed by
the snapshot still listing them there after a restart. Someone already
in the channel when RustCord opened, with no such restored time, has no
known join time — Discord sends none — so they get no timer at all,
rather than a made-up one counting from when RustCord opened. The same
applies to the built-in label.

## Build

```sh
cargo build --release --target wasm32-unknown-unknown
cp target/wasm32-unknown-unknown/release/voice_tags.wasm plugin.wasm
```

The crate has no dependencies and is not part of the RustCord workspace.
