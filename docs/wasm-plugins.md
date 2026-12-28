# External WebAssembly plugins

Put a folder containing `manifest.json` and `plugin.wasm` under `plugins/` next to
`rencord.json`. The original WASM plugin contribution is by ZroIsHere. Open
**Rencord Plugins → Your Plugins** and choose **Reload** to rescan. Reload
turns off all external plugins, as do logout, switching accounts and restarting.
Discovery reads only manifests. **Enable** shows the module's SHA-256. Compare
it with a trusted copy before confirming. Confirmation checks the bytes again.
The running copy stays in memory until disabled or reloaded. Files are never
watched, unpacked or automatically updated.

**Only enable trusted code.** What a plugin may do depends on the permissions
its manifest declares, and the enable screen lists them in plain language
beside the SHA-256 before anything runs. A plugin that may read outgoing text
can remember private text and insert it into a later message. There are no
imports, WASI, start functions, host actions, attachments or account data in
the API, and no plugin can send a message, join voice or call Discord.

Version 1 uses a manifest such as `{"api_version":1,"id":"example"}`. Use only
these two fields. IDs are 1–48 lowercase ASCII letters, digits, underscores or
hyphens. Duplicate IDs are skipped. Plugins run in ID order after built-ins.
Export one wasm32 memory named `memory` and at least one of `before_send` and
`before_edit`. Both receive the byte count as i32. Reserve the first 16 KiB of
memory for raw UTF-8 input at offset zero, without a terminator. Return i64
zero to leave it alone, or `(offset << 32) | byte_count` for replacement UTF-8.
For example, this module replaces the first ASCII lowercase a at the start of
a message with an uppercase A. Compile the WAT to a binary before installing.

```wat
(module
  (memory (export "memory") 1)
  (func (export "before_send") (param $len i32) (result i64)
    (if (i32.eq (i32.load8_u (i32.const 0)) (i32.const 97))
      (then (i32.store8 (i32.const 0) (i32.const 65))
            (return (i64.extend_i32_u (local.get $len)))))
    (i64.const 0)))
```

The scan accepts up to 64 directory entries, 64 KiB per manifest and 1 MiB
per module. Four guests can run, each with 16 MiB linear memory, one table
of up to 4,096 elements, 128 call levels and 100,000 fuel per call. The host
applies wasmi strict limits and caps types at 1,024, functions at 2,048, globals
at 256, exports at 64, data and element segments at 128 each, locals at 16,384
total and each function body at 64 KiB. Empty inputs and inputs above 16 KiB
are skipped. Output must fit 16 KiB and 2,000 UTF-16 units and contain
non-whitespace text. Bad results and traps leave the previous text intact.
Three failures disable the plugin.

## Version 2: permissions, settings and voice decoration

Version 2 manifests name the plugin, declare its permissions, and may declare
settings the host renders and stores:

```json
{"api_version":2,"id":"voice-tags","name":"Voice Tags",
 "description":"Server tag and elapsed time in the voice list.",
 "permissions":["decorate.voice"],
 "settings":[{"key":"show_elapsed","kind":"bool","label":"Show elapsed time","default":true}]}
```

`name` is required (up to 64 characters), `description` optional (up to 280).
The permission set is closed, and a manifest naming anything outside it is
rejected at scan: `text.outgoing` (the version 1 filter hooks) and
`decorate.voice`. A hook whose permission was not declared is never called,
whatever the module exports. Declaring both is allowed, and the enable screen
warns that together they let a plugin remember who it saw in voice and put
that into a message you send. Changing the manifest after the fingerprint is
shown — permissions included — refuses the confirmation. Version 1 manifests
keep working unchanged and imply `text.outgoing`.

Settings are `bool`, `text`, `number` (with `min` and `max`) or `select`
(with `options` of `{"value": "...", "label": "..."}`), at most 16, each with
a `key`, a `label`, an optional `description` and a `default` that fits the
kind. Values are saved in `rencord.json` and passed in every hook request as
`"settings": {...}`; only declared settings travel, with defaults filled in.

The `decorate_voice_participant` export has the same shape as the version 1
hooks: the host writes a UTF-8 JSON request at offset 0 (at most 16 KiB) and
the guest returns `(offset << 32) | byte_count` of a UTF-8 JSON answer, or
zero for "no opinion". IDs are decimal strings. The request holds the channel
and guild, the user (`id`, `username`, `global_name`, `bot`, and the worn
`server_tag` with `tag`, `badge` and `guild_id`, or null), voice `flags`
(`muted`, `deafened`, `streaming`, `video`), `elapsed_secs`, `is_me`, and
`settings`. It never holds message text. `elapsed_secs` is how long they
have been in the channel where RustCord knows the join: observed live, or
observed in an earlier run, restored, and confirmed by a snapshot still
listing them in that channel. It is `null` for someone in the initial
snapshot with no such restored time — Discord sends no join time, so a
plugin must show no timer for them rather than a made-up one counting from
when RustCord opened.

```json
{"chips":[{"text":"RSWN","badge":"https://cdn.example/badge.png","tone":"neutral","tooltip":"Server tag"}],
 "label":"12:34","label_tone":"muted"}
```

At most two chips per plugin (four drawn in total), chip text up to 12
characters, a tooltip up to 80, a label up to 16; `badge` must be an https
address. Chip tones are `neutral`, `accent` and `danger`; label tones are
`muted`, `accent` and `danger`. The host draws everything, in its own
colours, only where it fits before the row's marks. Chips are added beside
the built-in server-tag chip — a chip repeating the worn tag stands in for it
so it is never drawn twice, and no answer can remove it. A `"label"` string
replaces the built-in elapsed label and an explicit `"label": null` hides it,
which is how a plugin setting can turn it off; leaving `label` out keeps the
built-in one. Unknown answer fields are ignored; anything else outside the
shape above is malformed.

Answers are cached by exact request, so a redrawn row re-asks only when
something changed — the elapsed second included, which ticks labels once a
second and never per frame. Traps, fuel exhaustion and malformed answers
fall back to the built-in chip and label, and three failures disable the
plugin, as in version 1. `examples/plugins/voice-tags/` is a complete
version 2 plugin with source: it reproduces the built-in voice chip and
elapsed label through this API, hiding the label where `elapsed_secs` is
null.
