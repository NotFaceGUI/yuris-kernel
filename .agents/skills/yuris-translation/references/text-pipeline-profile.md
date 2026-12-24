# text_pipeline profile

A per-game translation profile. It is **tooling metadata**, not runtime state:
the hook never reads it. The exporter and validator use it to decide whether
the game has a recognisable name/ruby pipeline, and how to check translations.

- `eris-profile.template.json` — blank template.
- `eris-profile.example.json` — filled ERIS example (Euphoria-like; not
  authoritative for other games).

## Fields

| Field | Meaning |
|---|---|
| `schema` | `yuris-text-pipeline-1` |
| `source` | `template` / `ai` / `manual` / `example` |
| `adapter` | parser family; `eris` understands `\CHAR.NAME` / `MARK.SET` / `T(...)` |
| `codec` | source codec for script text / `char_def`; used unless `--text-codec` is explicit |
| `script_codec` | codec for the base character table / framework marks when it differs from `codec` (e.g. GBK text + CP932 names); `null` = same as `codec`. `cn`/`tw` variants still use their own variant codec |
| `char_def` | file containing `\CHAR.NAME` and `\CHAR.NAME.MARK.SET`; `null` if unknown |
| `text_define` | file containing `$T(36,25..27)`; `null` if unknown |
| `name_api` | command/GOSUB label that defines a character (`es.CHAR.NAME`) |
| `mark_api` | label that registers a recognition mark (`es.CHAR.NAME.MARK.SET`) |
| `arg_mapping` | argument positions: `match` = line prefix, `name` = name plate, `cg` = name-plate image |
| `marks` | recognition marks registered by `MARK.SET` |
| `two_part` | optional game convention for two-part names (e.g. `？？？／叶`); omit/null when not used |
| `ruby` | ruby marker triplets from `T(36,25..27)`; `null` when not found |
| `confidence` | per-field `high` / `medium` / `low` |
| `unresolved` | what the generator could not verify |

`name_api` / `mark_api` / `arg_mapping` are mandatory for character extraction;
without them the exporter emits no `characters` and no `meta.character_marks`
(raw mode).

## Inspect the game first

Use the unpacker to read the exact merged bytes the engine sees (no VM boot, no
game files modified):

```bash
# list virtual paths and sizes only
yu-cli unpack <project-root> --list

# extract a subtree (scripts / definitions)
yu-cli unpack <project-root> <out-dir> --path ysbin --name-codec cp932

# GBK/UTF-8 localized builds
yu-cli unpack <project-root> <out-dir> --path ysbin --name-codec gbk
```

Outputs `unpack-manifest.jsonl` (one entry per path/status) and
`unpack-summary.json`. Note: the engine's lookup key normalizes byte `0x5C` to
`/`, so a CP932/GBK filename whose multi-byte character has a `0x5C` trail byte
is split into extra path components. The bytes are still extractable; use the
manifest plus a raw hex view when the display name looks broken.

Then inspect:

- decoded `ysbin` scripts for `\CHAR.NAME` / `\CHAR.NAME.MARK.SET`;
- definition files (`data/script/UserDefine/...` in SDK projects) for
  `$T(36,25)`, `$T(36,26)`, `$T(36,27)`;
- `es_CharName.yst` / `es_Text.yst` for the official argument order and
  ruby/two-part parsing.

## ERIS syntax anchors (SDK 0.495)

These are the official labels the profile fields refer to; verify the same
labels/argument order exist in the target game before trusting a profile.

```text
#=es.CHAR.NAME
  $_PSTR(1) -> $CHAR.NAME.SCRIPT    // match string: line prefix
  $_PSTR(2) -> $CHAR.NAME.OUTSTR    // name-window display string
  $_PSTR(3) -> $CHAR.NAME.OUTCG     // name-plate CG
  @_PINT(4..9) -> GVAR/LVAR/colors

#=es.CHAR.NAME.MARK.SET
  $_PSTR(1) -> $CHAR.NAME.MARK     // recognition mark, e.g. 「

#=es.CHAR.NAME.SEARCH
  compares the line prefix with $CHAR.NAME.SCRIPT(n) + $CHAR.NAME.MARK(m)
  and cuts exactly strlen(match) bytes; the opening mark stays in the body

#=es.TX.RUBY.STR.SET
  called as GOSUB[#=es.TX.RUBY.STR.SET
                  pstr=$T(36,25) pstr2=$T(36,26) pstr3=$T(36,27)]
  // open / middle / close markers, each must be one character

#=es.TX.RUBY.CHK
  parses those markers in $TX; unmatched markers are ignored silently
```

The T(36,25..27) values live in the game's text-definition script (for SDK
projects usually `script/UserDefine/メイン定義.txt`); read them from the
data instead of assuming `≪`/`／`/`≫`.

## Quick start: copy the template

Do **not** start from a blank page. Copy the template and fill the candidate
ERIS structure first; the export probe below tells you which fields are right.

```bash
cp references/eris-profile.template.json <out>/game-profile.json
```

Minimum candidate for a compiled ERIS game:

```json
{
  "schema": "yuris-text-pipeline-1",
  "source": "ai",
  "adapter": "eris",
  "codec": null,
  "script_codec": null,
  "name_api": "es.CHAR.NAME",
  "mark_api": "es.CHAR.NAME.MARK.SET",
  "arg_mapping": { "match": 0, "name": 1, "cg": 2 },
  "marks": [],
  "two_part": null,
  "ruby": null
}
```

These are **candidate labels**, not verified values. Keep `codec`,
`char_def`, `text_define`, `two_part`, and `ruby` as `null` until the game
data proves them; `codec: null` lets the exporter auto-detect the script codec.
`marks: []` means "let the exporter observe `MARK.SET` calls"; fill it only with
marks you actually saw.

## Step 1: unpack and inspect

```bash
# virtual tree only
yu-cli unpack <project-root> --list

# compiled scripts
yu-cli unpack <project-root> .tmp/unpacked --path ysbin --name-codec cp932

# SDK/loose text definitions, if present
yu-cli unpack <project-root> .tmp/unpacked --path data/script --name-codec cp932
```

Look for:

```bash
find .tmp/unpacked -iname '*char*' -o -iname '*define*' -o -iname '*userdefine*'
grep -a -n 'CHAR.NAME'        .tmp/unpacked 2>/dev/null | head
grep -a -n 'T(36,25'          .tmp/unpacked 2>/dev/null | head
grep -a -n 'RUBY.STR.SET'     .tmp/unpacked 2>/dev/null | head
```

- A plain-text `char_def` is convenient but **not required**: compiled scripts
  are still scanned structurally by `name_api`.
- If only `.ybn` files exist, `grep -a` may still find the ASCII label names,
  but the `$T(36,25..27)` values may not be recoverable. In that case leave
  `ruby: null` and record it in `unresolved`.
- Do not infer a file name (`キャラ名定義.txt`) from another game.

## Step 2: export probe (the important loop)

Run the exporter with the candidate profile:

```bash
yu-cli export <project-root> .tmp/profile-probe \
  --format translate-json \
  --text-profile <out>/game-profile.json
```

Then inspect the result:

```bash
python - <<'PY'
import json
v = json.load(open('.tmp/profile-probe/translate.json', encoding='utf-8'))
print('characters:', len(v['characters']))
print('pipeline:', json.dumps(v['meta'].get('text_pipeline'), ensure_ascii=False))
print('marks:', json.dumps(v['meta'].get('character_marks'), ensure_ascii=False))
for c in v['characters'][:8]:
    print(repr(c['match']), '|', repr(c['name']))
PY
```

Decide from the result:

| Observation | Meaning | Action |
|---|---|---|
| `characters > 0`, sample `match`/`name` look sane | `name_api` + `arg_mapping` correct | keep them |
| `characters == 0` | wrong `name_api`, wrong args, or game has no name table | try known ERIS labels / swap `match`/`name`; if still 0, record `unresolved` |
| `character_marks` non-empty | `mark_api` correct; these are the real marks | copy the values into `marks` |
| `character_marks` empty | `mark_api` wrong, or game registers none | inspect source lines for a suffix mark; do not invent `「『（` |
| sample `match` contains `／` | game uses two-part names | set `two_part.separator` to that exact character |
| no `／` in any `match` | no two-part convention observed | keep `two_part: null` |
| text sample contains `U+FFFD` or looks like mojibake | wrong `codec` for the script text | set `codec` (`gbk` / `utf8` / ...) and re-probe |
| ruby still `null` | not verified yet | leave it; validator will skip ruby checks |

`meta.character_marks` is observed output. `meta.text_pipeline.marks` is what
the profile asserts. Prefer moving observed marks into the profile once you
have confirmed them, so the profile is self-contained.

If `characters == 0`, inspect the source lines directly for the prefix form:

```bash
grep -a -n '「' .tmp/unpacked/ysbin/*.ybn 2>/dev/null | head
```

The goal is to see whether the line prefix is `name「…」`, `name『…』`,
`name（…）`, or something else. That tells you which marks to look for, not
which mark the engine registered.

## Step 3: find and read `char_def` / `text_define`

`char_def` is the file that contains the `CHAR.NAME` definition calls in
plain text. It is optional for compiled extraction. Its value is a **virtual
path under the mounted data root**, exactly as shown by `unpack --list`; for a
loose SDK project that is `script/UserDefine/...`, not `data/script/...`.
If found, put it in the profile with `/` separators:

```json
"char_def": "script/UserDefine/キャラ名定義.txt"
```

`text_define` is the file containing `$T(36,25..27)`. If found:

```bash
grep -a -n 'T(36,25\|T(36,26)\|T(36,27)' <extracted-file>
```

Read the actual strings assigned to those slots and put them in:

```json
"ruby": { "open": "≪", "mid": "／", "close": "≫" }
```

Each marker must be exactly one character (`es.TX.RUBY.STR.SET` rejects
anything else). If the file is not available, keep `ruby: null` — never copy
another game's markers just because it is ERIS.

## Step 4: finalize the profile

1. Set `source` to `ai` (generated by an AI) or `manual`.
2. Fill `confidence` only for fields you actually checked:
   ```json
   "confidence": { "name_api": "high", "arg_mapping": "high", "marks": "high", "ruby": "low" }
   ```
3. Put every unverified field in `unresolved`, for example:
   ```json
   "unresolved": [
     "text_define not found in the pack; ruby left null",
     "char_def path not present; characters come from compiled scripts"
   ]
   ```
4. Re-run the export probe. It must show the same characters/marks you used to
   fill the profile.
5. Run the validator on the final export:
   ```bash
   python scripts/validate_translate.py <out>/translate.json
   ```

## Template modification cheat-sheet

| Situation | Change |
|---|---|
| Standard ERIS compiled game | keep `name_api`/`mark_api`; `arg_mapping` 0/1; `marks: []` initially |
| `characters` empty | try `mark_api` variants or swap `match`/`name`; check `codec` |
| GBK/UTF-8 localized build | set `"codec": "gbk"` / `"utf8"` |
| Plain text name table exists | set `char_def` to its virtual path |
| Ruby definition file exists | set `text_define` and fill `ruby` from `$T(36,25..27)` |
| No ruby definition available | keep `ruby: null`, add to `unresolved` |
| Exported matches contain `／` | set `two_part.separator` to that character |
| No two-part names | keep `two_part: null` |
| Name-window string is arg 2, not arg 1 | swap `arg_mapping.match` / `arg_mapping.name` and re-probe |

`arg_mapping.cg` is recorded for documentation; the current exporter only uses
`match` and `name`.

## AI generation recipe

Use this as the task prompt when another AI must generate a profile:

```text
You are generating a YU-RIS text_pipeline profile for one game.

1. Run:
   yu-cli unpack <game> --list
   yu-cli unpack <game> .tmp/unpacked --path ysbin --name-codec cp932
2. Copy references/eris-profile.template.json and fill only the candidate
   ERIS fields: name_api, mark_api, arg_mapping, codec.
3. Run:
   yu-cli export <game> .tmp/profile-probe --format translate-json \
     --text-profile <profile>
4. Read .tmp/profile-probe/translate.json. Check:
   - characters count and the first match/name pairs
   - meta.character_marks
   - whether any match contains a two-part separator
5. Fill marks, two_part, char_def, text_define, ruby only from observed data.
   If a value cannot be observed, keep it null and add it to unresolved.
6. Re-run the export probe and confirm the same characters/marks.
7. Report: profile JSON, characters count, marks, two-part usage, ruby source,
   confidence, unresolved fields.
Do not assume another game's markers or file paths.
```

## Common failures

| Symptom | Likely cause | Fix |
|---|---|---|
| `characters=0` | `name_api` wrong or args swapped | use the probe loop above |
| name plate always empty | `arg_mapping.name` points to CG/empty arg | swap/adjust args |
| two-part name prefix leaks into body | `two_part.separator` missing | set it to the observed separator |
| ruby not checked by validator | `ruby: null` | find `$T(36,25..27)` or accept ruby checks skipped |
| validator flags a mark the game does not use | copied another game's `marks` | use observed `meta.character_marks` or `marks: []` |
| profile export works, runtime still Japanese | `--translate` not passed | run `yu-cli run ... --translate ...`; profile is not runtime state |
| edited `translate.json` but `.yusub` runtime is unchanged | `.yusub` not repacked | re-run validator, then `yu-cli pack-translation` (`.yusub` is generated output) |
| `.yusub` fails with codec mismatch or `fmt.*` | pack/runtime `--patch` differ, or file is corrupt/hand-edited | align `--patch` and repack from JSON; never patch `.yusub` by hand |

## Consumption

- Exporter: with a profile, fills `characters` / `meta.character_marks` /
  `meta.text_pipeline` and applies the profile's argument mapping and marks.
  Without one, it emits no characters and no semantic metadata.
- Validator: reads `meta.text_pipeline` for recognition marks, ruby markers,
  and the two-part separator; checks text prefixes against
  `match_translation`. CLI flags override the profile; with neither, those
  checks are skipped with a warning.
- Runtime hook (JSON or precompiled `.yusub`): **profile-agnostic**; it only
  replaces `WORD` payloads and GOSUB string arguments by their
  `(script_id, pc, arg)` coordinates. It never parses the name table or ruby
  markers. `.yusub` just stores the already-encoded table built by the same
  loader; validation/profile work is still done on `translate.json`.

## Name table and runtime

The name table (`char_def`) is **static script data**. The profile tells the
exporter where to find it and which argument is the match string / name plate;
the runtime never reads the name table and never parses `／`, `≪…≫`, or
recognition marks.

- With the runtime `--translate` hook: the hook replaces the exported GOSUB
  arguments and `WORD` payloads by coordinate. The profile is irrelevant at
  runtime; it only made the export/validation correct.
- Without the runtime hook (data-layer patch): the exported translations must
  be written back into the scripts/packs themselves. `unpack` is currently
  read-only and does not rebuild YSTB/YPF, so this path is not implemented yet.

So "profile replaces runtime semantics" is true, but it does **not** remove the
need for a replacement mechanism: either the runtime hook or a data-layer
rewrite. The profile only moves semantic knowledge out of both.

## Graceful degradation

No profile, or any field `null` / `unresolved`:

- do not split names
- preserve all prefixes and ruby markers verbatim
- skip semantic checks
- translate only the text

This is the raw mode and works for any game.
