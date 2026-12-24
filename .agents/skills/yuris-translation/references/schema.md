# translate.json schema (yuris-translate-2)

Produced by:

```bash
yu-cli export <project-root> <out-dir> --format translate-json \
  --text-profile <profile.json>
```

Without `--text-profile` the exporter is in raw mode: `characters` is empty and
no name/ruby semantics are emitted. The profile only affects export/validation,
never runtime execution.

UTF-8, no BOM, one JSON object. `characters`, `choices`, `literals`, and `text`
are present in the JSON; CSV tables and human-readable copies are not produced in
this mode.

## Top level

```json
{
  "schema": "yuris-translate-2",
  "meta": { ... },
  "characters": [ ... ],
  "choices": [ ... ],
  "literals": [ ... ],
  "text": [ ... ]
}
```

### `meta` (read-only)

| Field | Meaning |
|---|---|
| `project_root`, `data_root` | absolute paths used for the export |
| `text_codec` | `cp932` / `gbk` / `big5` / `cp949` / `cp1252` / `utf8` for compiled text |
| `text_codec_source` | `auto` / `cli` / `default` |
| `text_tunnel` | `true` = `sjis_ext.bin` was loaded and used to decode extended characters |
| `script_key`, `script_key_source` | YSTB XOR key and how it was resolved |
| `character_marks` | recognition marks observed from the profile's `mark_api`, per variant (empty in raw mode) |
| `text_pipeline` | the profile used for this export: adapter, char/text definition paths, API labels, argument mapping, marks, ruby markers, two-part separator (absent in raw mode) |
| `counts` | `characters`, `choices`, `literals`, `word_units`, `scenario_units`, `text` (= word + scenario) |

`counts` must match array lengths; the validator checks it.

Legacy `yuris-translate-1` files are still loadable: their `display` /
`display_translation` fields were the arg0 match string. New exports always use
`yuris-translate-2` with `match` / `match_translation`.

## `characters[]`

One entry per character definition, in game-definition order.

```json
{
  "key": "character:base:data\\script\\userdefine\\キャラ名定義.txt:0",
  "variant": "base",
  "table": "data\\script\\userdefine\\キャラ名定義.txt",
  "index": 0,
  "match": "【優理】",
  "name": "優理",
  "script_id": 77,
  "pc": 3,
  "codec": "cp932",
  "match_translation": "",
  "name_translation": ""
}
```

| Field | Meaning | Editable |
|---|---|---|
| `key` | stable coordinate: `character:{variant}:{table}:{index}` | no |
| `variant` | `base` / `cn` / `tw` (language build) | no |
| `table` | source script path of the definition table | no |
| `index` | 0-based definition order within `table` | no |
| `match` | **match string** (official `es.CHAR.NAME` arg 1): the dialogue-line prefix before the recognition mark, usually with brackets/honorific; may be a two-part name (e.g. `？？？／叶`) | no |
| `name` | **name-window display string** (arg 2): what the name plate shows; may be empty when the plate uses a CG or a variable | no |
| `script_id`, `pc` | runtime call site of `es.CHAR.NAME` (used to replace the two string args) | no |
| `codec` | codec of this definition script | no |
| `match_translation` | translated **match string**; must keep bracket marks and stay identical to the translated prefix used in every `text` line | **yes** |
| `name_translation` | translated **name-window display string**; only affects the name plate, never line matching | **yes** |

If `match` starts/ends with a mark pair (`【】`, `「」`, `『』`, `（ ）`, `()`,
`“”`), `match_translation` must keep the same pair.

Two-part names: when `match` has a separator (e.g. `？？？／叶`) and
`name` is the left segment (`？？？`), keep the `／` and both segments in
`match_translation` (`？？？／叶`), and translate `name_translation` as the
left segment shown on the name plate. Dropping the right segment from
`match_translation` or from the text prefix makes `es.CHAR.NAME.SEARCH` miss:
the name plate stays empty and the whole prefix leaks into the body.

If `name` is empty (CG/variable name plate), leave `name_translation` empty.
Never write a CG filename or asset path into it.

Filling `match_translation` is a commitment: every `text` entry whose source
starts with that `match` string must also be filled. Leaving a text entry empty
keeps the original prefix, which no longer equals the translated match string;
the validator reports it as an error. If you only want to translate the name
plate, leave `match_translation` empty.

## `choices[]`

One entry per string argument of `GOSUB("ES.SEL.SET"|"ES.CSEL.SET", …)`.
The runtime replaces the argument at the call site before the callee stores it,
so the option label is translated without touching layout parameters.

```json
{
  "key": "choice:s123:pc15:arg0",
  "script_id": 123,
  "pc": 15,
  "arg": 0,
  "codec": "cp932",
  "text": "キャラクターの読込・表示",
  "translation": ""
}
```

| Field | Meaning | Editable |
|---|---|---|
| `key` | `choice:s{script_id}:pc{pc}:arg{arg}` | no |
| `script_id` | script containing the `GOSUB` | no |
| `pc` | instruction index of the `GOSUB` | no |
| `arg` | 0-based evaluation order after the label window | no |
| `text` | original option label | no |
| `translation` | translated option label | **yes** |

## `literals[]`

Script string constants (`0x4D` records), including buttons, menus, dialogs,
messages, and internal IDs. `context` is the display/consumer context:

- `GOSUB` → the called label (`es.BT.NAME.SET`, `ES.SEL.SET`, …);
- other commands → the command name (`DIALOG`, `MENU`, `LET`, `CG`, …).

```json
{
  "key": "literal:s112:pc13:w1:s0",
  "script_id": 112,
  "script_path": "data\\script\\userdesign\\jp_0036.txt",
  "pc": 13,
  "command": "GOSUB",
  "context": "es.BT.NAME.SET",
  "window": 1,
  "segment": 0,
  "codec": "cp932",
  "text": "■スタート",
  "translation": ""
}
```

| Field | Meaning | Editable |
|---|---|---|
| `key` | `literal:s{script_id}:pc{pc}:w{window}:s{segment}` | no |
| `script_id`, `pc` | script and instruction | no |
| `window` | 0-based window index in the command | no |
| `segment` | 0-based quoted-segment index inside that window payload | no |
| `context` | display API or command consuming the string | no |
| `text` | original decoded constant | no |
| `translation` | translated constant | **yes** |

Translate only display/message entries. Internal IDs (`■SAVE`, `■Page01`,
asset paths, layer names, `es.BT.KEY.SET` values, `ES.SEL.GO` actions) must stay
empty. Fixed-cell UI labels must preserve the source width class; see
`references/style-guide.md`.

## `text[]`

Two sources share the array.

### `source: "word"` (compiled `WORD` text)

```json
{
  "key": "word:s123:pc0",
  "source": "word",
  "script_id": 123,
  "script_path": "data\\script\\userscript\\example.txt",
  "pc": 0,
  "unit": 0,
  "line": 1,
  "codec": "cp932",
  "text": "優理「あ、こんにちは……」",
  "translation": ""
}
```

| Field | Meaning |
|---|---|
| `key` | `word:s{script_id}:pc{pc}` |
| `script_id` | `ystNNNNN.ybn` number |
| `pc` | instruction index inside that script (stable for a build) |
| `unit` | ordinal of the `WORD` within the script |
| `line` | 1-based text line (`RETURNCODE` count + 1) |
| `text` | original decoded text (UTF-8) |
| `translation` | translated text (fill this) |

### `source: "scenario"` (external scenario file)

```json
{
  "key": "scenario:cn:sc_cn_scenario/saku_01_00.txt:56:0",
  "source": "scenario",
  "variant": "cn",
  "file": "sc_cn_scenario/saku_01_00.txt",
  "line": 56,
  "seq": 0,
  "kind": "macro",
  "macro": "LC",
  "scene": "saku_01_00",
  "label": "RP_ona001",
  "codec": "gbk",
  "text": "【大姊姊】「真伤脑筋……」",
  "translation": ""
}
```

| Field | Meaning |
|---|---|
| `key` | `scenario:{variant}:{file}:{line}:{seq}` |
| `variant` | `base` / `cn` / `tw` |
| `file` | path inside the mount (`/` separators) |
| `line` | 1-based file line |
| `seq` | 0-based ordinal of the unit within that line (multiple macros per line) |
| `kind` | `macro` (a `\LC`/`\LE`/`\LT`-style line) or `text` (bare/inline text) |
| `macro` | macro name for `kind=macro`; leading command for inline text; `-` for bare lines |
| `scene`, `label` | nearest `#` scene/label markers (context only) |
| `text` | original decoded text (UTF-8) |
| `translation` | translated text (fill this) |

## Invariants

1. `key` values are unique across `characters` + `choices` + `literals` + `text`.
2. `meta.counts.characters == len(characters)`,
   `meta.counts.choices == len(choices)`, and
   `meta.counts.literals == len(literals)` (when present).
3. `meta.counts.word_units + meta.counts.scenario_units == len(text)`.
4. `codec` is metadata; never change it to “fix” encoding.
5. Do not add or remove entries. Empty `translation` means “keep original”.
6. Do not add fields the importer does not know; only fill the translation
   fields.

## Runtime import

```bash
# translate.json directly
yu-cli run <project-root> --translate <out-dir>/translate.json
yu-cli serve <project-root> --translate <out-dir>/translate.json
yu-cli run <project-root> --mode desktop --translate <out-dir>/translate.json

# optional precompiled runtime format (.yusub); see docs/formats/yusub.md
yu-cli pack-translation <project-root> <out-dir>/translate.json --patch <mode>
yu-cli run <project-root> --patch <mode> --translate <out-dir>/translate.yusub
```

Android: `run-config.json` / intent extra `translate` = absolute path (`.json` or
`.yusub`). The single `--translate` switch auto-detects format by `.yusub`
extension or `YSUB` magic.

Behavior:

- `.yusub` is a generated artifact, never edit it by hand: `yu-cli pack-translation`
  runs the same encoding/tunnel allocation as JSON loading, serializes the already
  encoded `TranslationTable` plus the merged tunnel table (including `sjis_ext.bin`),
  and self-checks decode/re-encode byte equality. Edit/validate `translate.json` then
  repack after every translation change.
- `.yusub` fixes `default_codec` at pack time and must match the runtime `--patch`
  display codec; mismatch is a hard error (no silent fallback). Runtime UIF
  `transform` rules still come from the runtime patch profile. Corrupt/truncated
  files report explicit `fmt.*` errors; see `docs/formats/yusub.md`.

- `WORD` entries are keyed by `(script_id, pc)`; `text`/`choices` coordinates as
  above; external scenario lines are rewritten before the v555 `LET` array is
  filled.
- `literals` rewrite the matched quoted segment at command-cache build time
  `(script_id, pc, window, segment)`; all later evaluations see the translated
  string. Internal IDs left empty stay byte-identical.
- Entries not present in the file keep the original text; literals/UI strings
  not exported here are not touched.
- GBK/Big5 projects encode translations directly. CP932 projects encode what
  CP932 can represent directly and allocate new SJIS tunnel codes for the rest,
  extending the game's own `sjis_ext.bin` mappings; the renderer receives the
  extended table.
- A translation with a line break inside a `scenario` entry is rejected at load
  time (the DSL is one physical line per entry).
