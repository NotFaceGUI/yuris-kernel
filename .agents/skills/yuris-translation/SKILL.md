---
name: yuris-translation
description: Translate YU-RIS games from the `translate.json` produced by `yu-cli export --format translate-json`, and optionally precompile the validated file with `yu-cli pack-translation` into the runtime `.yusub` binary format. Use this whenever the user asks to translate or 汉化 a YU-RIS game, fill/repair a translate.json, keep 角色名统一 (character-name consistency), translate 剧情/台词 (scenario or dialogue), validate a translation before importing it, or precompile/prepare a `.yusub` runtime translation. It first asks whether to analyze/generate a per-game text profile (recommended), reuse an existing profile, or run raw; then covers character glossary rules, plot translation style, control-token preservation, per-codec (CP932/GBK/Big5) encoding checks, and `.yusub` packing/runtime codec rules.
---

# YU-RIS Translation

Translate a YU-RIS game from a single `translate.json`. The file is produced by the
project's exporter; treat it as the **only** translation editing surface — do not edit game
scripts, packs, or exported CSV files. For startup-sensitive targets (handhelds, Android,
release packages), `yu-cli pack-translation` can compile the validated JSON into a runtime
`.yusub` binary; `.yusub` is a generated artifact — never hand-edit it, always change the
JSON and repack.

## MUST: ask the user which mode before doing anything

When this skill is invoked, do **not** export, edit, or silently assume a mode.
First ask the user one concise question with these choices:

1. **Analyze and generate a profile (recommended)** — there is no profile yet.
   Use `yu-cli unpack` plus the export-probe loop to inspect the game, generate
   `text-profile`, then export with full character/two-part/ruby semantics.
2. **Use an existing profile** — the user already has a profile. Ask for its
   path, run one export probe, and report `characters` / `marks` before
   translating.
3. **Raw mode** — no profile. Only body/literals/choices are exported;
   `characters` is empty, name prefixes are not split, and two-part/ruby checks
   are skipped. State this consequence explicitly.
4. **Data-layer patch** — rewrite YSTB/YPF with another tool. This skill only
   produces `translate.json` for the runtime hook; stop and tell the user it is
   out of scope.

Recommendation rules:

- If the user wants character names, name consistency, two-part names, or ruby,
  **mode 1 is required**; recommend it by default.
- If the user only wants prose and accepts untranslated name plates, raw mode is
  allowed — but never start raw silently.
- Never write a profile from another game's values; use
  `references/profile-generation.zh.md` and leave unverified fields `null` with
  `unresolved`.

Only after the user answers, continue with §0.

Ask with wording equivalent to:

```text
这个游戏要用哪种翻译模式？
A. 分析并生成 profile（推荐）：先 unpack/探针分析游戏，生成每作 profile，
   再导出；支持角色名、二段名、ruby 语义。
B. 复用已有 profile：你提供 profile 路径，我先探针确认 characters/marks。
C. Raw 模式：没有 profile，只翻正文/literals/choices；不导角色表，
   不处理名字前缀、二段名和 ruby。
D. 数据层回写：用其它工具改 YSTB/YPF；本 skill 不负责。
```

## 0. Input

```bash
yu-cli export <project-root> <out-dir> --format translate-json \
  --text-profile <profile.json>
# => <out-dir>/translate.json   (schema: yuris-translate-2)
```

Without `--text-profile` the exporter is in raw mode: `characters` is empty and
no name/ruby semantics are emitted. Use `references/eris-profile.template.json`
as the starting point and fill it from the game data (see §1).

`translate.json` contains four arrays:

- `characters`: the in-game character-name table (`match` + `name`);
- `choices`: option labels passed to `ES.SEL.SET` / `ES.CSEL.SET`;
- `literals`: script string constants (buttons, menus, dialogs, messages, and
  internal IDs — see §2.5);
- `text`: compiled `WORD` text plus external-scenario text.

Every entry has a stable `key`. Translation fields are:

| Entry | Fields you fill |
|---|---|
| `characters[i]` | `match_translation`, `name_translation` |
| `choices[i]` | `translation` |
| `literals[i]` | `translation` (only display/message entries) |
| `text[i]` | `translation` |

If an entry is left empty, the game keeps the original text. Never edit `key`,
`meta`, `schema`, `codec`, coordinates, or counts.

**Match-string exception:** if you fill `match_translation` for a character,
every `text` entry whose source starts with that `match` string must also be
filled. An empty text entry keeps the original prefix, which no longer equals
the translated match string, so `es.CHAR.NAME.SEARCH` misses. If you only want
to translate the name plate, leave `match_translation` empty and fill only
`name_translation`.

## 1. Inspect `meta` first

Read `meta.text_codec`, `meta.text_tunnel`, `meta.text_pipeline`, and each
entry's `codec` before writing a single character:

- `meta.text_pipeline` is the per-game adapter produced by `yu-cli export
  --text-profile`. It says which API/argument positions/recognition marks/ruby
  markers/two-part separator this game actually uses. **If it is absent, run in
  raw mode**: do not split names, do not rewrite ruby markers, and skip the
  semantic checks that depend on it. Never assume ERIS defaults.
- `cn` variant → **Simplified Chinese**, target codec usually `gbk`.
- `tw` variant → **Traditional Chinese**, target codec usually `big5`.
- `cp932` → original Japanese. The runtime loader can encode Chinese with
  CP932 where possible and allocate new SJIS tunnel codes for the rest
  (extending the game's own `sjis_ext.bin`). So a CP932 project is a valid
  target for a Chinese translation **when the game is played through the
  runtime `--translate` hook** (`translate.json` or `.yusub`); the validator
  accepts it by default.
- GBK/Big5 projects encode directly and have no tunnel fallback: any character
  the codec cannot encode is a hard error.
- For a **data-layer patch** (rewriting packs instead of runtime hook), CP932 can
  only carry characters already present in its table/`sjis_ext.bin`; validate
  with `--no-cp932-tunnel`.

To inspect the real script data (name definitions, `es_CharName.yst`,
`es_Text.yst`, macros) without executing it:

```bash
yu-cli unpack <project-root> --list                 # virtual paths + sizes
yu-cli unpack <project-root> .tmp/unpacked --path ysbin --name-codec cp932
```

`unpack` merges packs/loose files exactly as the engine mounts them and writes
`unpack-manifest.jsonl` plus `unpack-summary.json`; it never modifies the game.
Use the extracted bytes to fill `text_pipeline`.

### Generating a profile (when the export has no `meta.text_pipeline`)

Do not invent values. Use the template + export probe loop:

```bash
cp references/eris-profile.template.json <out>/game-profile.json

# candidate ERIS structure only; keep char_def/text_define/two_part/ruby null
# name_api=es.CHAR.NAME, mark_api=es.CHAR.NAME.MARK.SET, match=0, name=1

yu-cli export <project-root> .tmp/profile-probe --format translate-json \
  --text-profile <out>/game-profile.json
```

Then inspect `.tmp/profile-probe/translate.json`:

- `characters > 0` → `name_api` + `arg_mapping` are correct; sample
  `match`/`name` should look sane.
- `meta.character_marks` → the actual recognition marks; put those exact
  values into `marks` (empty `marks` means "observe, don't assert").
- any `match` containing `／` → set `two_part.separator` to the observed
  character; otherwise keep it null.
- `ruby` stays null until you find `$T(36,25..27)` in `text_define`; never
  copy `≪／≫` from another game.
- `characters == 0` → wrong API/args; adjust and re-probe.
- Anything unverified goes into `unresolved`; do not guess.

Full step-by-step (including the AI prompt and common failures):
`references/text-pipeline-profile.md`.
Chinese quick guide for humans/AI: `references/profile-generation.zh.md`.

## 2. Character names first (角色统一)

Translate `characters` before `text`, then build a glossary in memory:

```text
(variant, source match string) -> translated match string
```

The character definition API in the profile (`name_api`; ERIS uses
`es.CHAR.NAME`) takes two different strings:

- `match` = **match string** (arg 1): the dialogue-line prefix searched by
  `es.CHAR.NAME.SEARCH`. It may carry brackets/honorific, or be a two-part name
  (e.g. `？？？／叶`).
- `name` = **name-window display string** (arg 2): what the name plate shows.
  It never participates in line matching.

Rules:

1. The matching invariant: if a source line starts with `match` + a
   recognition mark registered by the game (profile `marks` /
   `meta.character_marks`), the translation must start with
   `match_translation` + the same mark. Otherwise the name plate stays empty
   and the whole prefix leaks into the body. If you fill `match_translation`,
   fill **every** text line that starts with that match string; an empty line is
   not safe because it keeps the old prefix.
2. `match` may carry brackets/honorific (`【優理】`, `優理ちゃん`). Keep the
   bracket style; translate only the inner text. `match_translation` must keep
   the same opening/closing marks.
3. `name` only controls the name plate. Translate it as an independent display
   string; do not use it for line prefixes. If `name` is empty (name plate uses a
   CG or a variable), leave `name_translation` empty — never write a CG filename
   or asset path.
4. If `match == name` (common in older works), `match_translation` and
   `name_translation` should be the same string unless the user asks otherwise.
5. Two-part names: `match` has a separator (e.g. `？？？／叶`) with
   `name = 表示名` (`？？？`). Keep the `／` and both segments in
   `match_translation`; `name_translation` is the left segment shown on the
   plate. Do not drop the right segment from the match string or from text
   prefixes — that is the whole purpose of the two-part form.
6. Do not translate names phonetically differently in different lines. If a
   character is missing from `characters`, create a sidecar glossary note
   (`glossary.md` next to `translate.json`) and reuse that spelling everywhere.
7. `cn` and `tw` are separate variants: use Simplified for `cn`, Traditional for
   `tw`; never copy one variant's names into the other.
8. Preserve honorific information when it matters to the relationship
   (`さん`/`ちゃん`/`先輩` → natural Chinese such as 小姐/先生/前辈/小…, or keep the
   Japanese suffix if the project's style guide says so). Be consistent per
   character, not per line.
9. The glossary is the source of truth for speaker prefixes:
   `【Big Sister】「…」` → `【大姐姐】「…」` (cn) / `【大姊姊】「…」` (tw).
   Use the `match_translation` side of the pair here, not `name_translation`.

## 2.5 UI literals and choices (按钮/菜单/选项)

`choices` are the select-menu option labels. `literals` are script string
constants; `context` tells you where the string is consumed:

| `context` | Meaning | Action |
|---|---|---|
| `es.BT.NAME.SET` | button display name | translate visible Japanese labels |
| `DIALOG` / `MENU` / `es.DIALOG.YESNO.SET` | dialog/menu text | translate |
| `es._mes` | in-game message/error text | translate user-facing messages; leave debug-only text if unsure |
| `ES.SEL.SET` | option label (duplicated in `choices`) | translate via `choices`; keep both consistent if you fill both |
| `LET` / `STR` / `IF` | may build a later dialog/message | translate only human sentences, never identifiers |
| `CG` / `CGACT` / `CGINFO` / `TEXT` / `es.SP.*` / `es.BT.KEY.SET` / `ES.SEL.GO` | asset, layer, key, or action IDs | **do not translate** |

Rules:

1. Buttons/options are part of the translation surface; leaving a visible
   Japanese label empty is a defect unless it is an internal ID or a
   pre-rendered image button (see below).
2. Keep the original **width class**. Fixed-cell YU-RIS UIs center by full-width
   character cells. If the source label is all full-width, write Latin letters,
   digits, and spaces in full-width too:
   - `Ｅ－ｍｏｔｅ機能紹介` → `Ｅ－ｍｏｔｅ功能介绍` (not `E-mote 功能介绍`)
   - `β４機能紹介` → `β４功能介绍`
   - `テスト１` → `测试１`
   Mixing half-width ASCII into a full-width label shifts the text off-center.
3. Do not translate names that are clearly internal (`■SAVE`, `■Page01`,
   `■Check1`, `■グループ01`, asset paths, `CG`/layer IDs). They are keys, not
   prose; changing them can break lookups.
4. Pre-rendered image buttons (common for the bottom system bar: `セーブ`,
   `ロード`, `クイックセーブ`, …) contain no script text. Text translation
   cannot change their pixels; they need an asset replacement or a button-system
   change. Do not fake entries for them.

## 3. Plot translation (剧情/台词)

Translate `choices` first where they occur, then `text` entries line by line:

- Use the surrounding entries in the same `file`/`scene` (`scenario`) or the same
  `script_path` (`word`) as context. Read before and after; do not translate a
  line in isolation when it is a continuation.
- Keep the original meaning, tone, and character voice. Do not add exposition,
  merge lines, split lines, or reorder entries. One entry = one displayed line.
- For `choices`, translate the option as a button label: short, natural, and
  consistent with the character glossary when a name appears.
- Keep speaker prefixes and quotation marks exactly as in the source:
  `【…】`, `「…」`, `『…』`, `（…）`, `“…”`. Translate the words inside; keep the
  marks. The prefix name must be the glossary's `match_translation` (the match
  string), never the `name_translation` used for the name plate.
- Two-part prefixes: `？？？／叶「…」` keeps `／叶` in the translated prefix; do
  not collapse it to `？？？「…」`.
- Ruby: keep the source notation `≪表記／読み≫` intact. Translate the base
  `表記` and the reading `読み` inside the markers, keep both marker characters
  and the `／` separator, and never drop or rewrite the markers to `《》`,
  `«»`, etc. The engine's `es.TX.RUBY.CHK` silently treats unmatched markers as
  normal text, so a flattened ruby loses the reading without an error. The
  reading is plain text: the engine does not require kana, so Chinese, pinyin,
  or romaji readings are allowed. Keep readings short — the renderer assumes
  each ruby character uses the configured ruby width, so long or half-width
  readings can look spaced out or overlap. Chinese readings use the CP932
  tunnel; pinyin is directly encodable. If the user explicitly wants ruby
  removed, flatten it and record that decision.
- Preserve control tokens verbatim: `\n`, `\r`, `\t`, `\\xNN`-style escapes,
  `%s`/`%d`/`%02d`-style format specifiers, and `$VARIABLE` references. Count
  them; do not translate, add, or drop them.
- Do not translate ASCII asset IDs, command names, file names, or numbers that
  are data rather than prose.
- Chinese punctuation: use full-width punctuation consistently (`，。！？`), keep
  the source's ellipsis/dash style if it carries rhythm; do not mix half/full
  width per line.
- Onomatopoeia/SFX: use an established Chinese equivalent of similar length;
  keep recurring SFX consistent across scenes.
- Keep line length close to the original. Aim for ≤ 1.5× the source character
  count; > 2× risks UI overflow and is reported by the validator.
- Erotic/adult content: translate plainly and faithfully; do not censor unless
  the user asks.

## 4. Write back

- Keep the file UTF-8, same schema, same entry order, same keys.
- Fill only the translation fields listed above.
- Do not add comments or trailing text to the JSON.
- If a translation is intentionally left empty, record why in your final report
  (the game will show the original).

Runtime use (no game data is modified):

```bash
yu-cli run <project-root> --translate <out-dir>/translate.json
```

Android: `translate` in `run-config.json` / the `translate` intent extra.

### Optional precompiled runtime format (`.yusub`)

For faster startup (handhelds/Android/release packaging), compile the validated JSON
offline so the runtime skips JSON parsing, source double-byte scanning, and tunnel
allocation:

```bash
yu-cli pack-translation <project-root> <out-dir>/translate.json \
  [<out-dir>/translate.yusub] --patch original
yu-cli run <project-root> --patch original --translate <out-dir>/translate.yusub
```

- Output defaults to `<translate.json dir>/translate.yusub`; `--patch` defaults to
  `auto` and **must match the runtime `--patch` display codec**. Pack on the same
  project/data root/script key as runtime.
- Packing embeds the merged tunnel table (including the game's `sjis_ext.bin`), so the
  target no longer needs the external tunnel file. Runtime UIF `transform` rules are
  taken from the runtime patch profile and preserved.
- `.yusub` is generated output: after every JSON edit, re-run validation and re-pack.
  Never translate or patch `.yusub` by hand. `--translate` auto-detects format by
  `.yusub` extension or `YSUB` magic; Android `translate` accepts an absolute `.yusub`
  path too.
- A pack-time/runtime codec mismatch or corrupt/truncated `.yusub` is a hard load error
  (no silent fallback). Binary layout, layout checks, and error codes:
  `docs/formats/yusub.md`.

## 5. Validate before reporting

Run the bundled validator:

```bash
python scripts/validate_translate.py <out-dir>/translate.json
```

Validate `translate.json` **before** packing: this validator checks JSON only, not
`.yusub`. `yu-cli pack-translation` performs its own decode/re-encode roundtrip
self-check, but it cannot fix translation or encoding errors already present in the JSON.

Options:

```text
--codec cp932|gbk|big5|cp949|cp1252|utf8|auto   override the per-entry codec (default: use file)
--allow-unencodable           downgrade encoding failures to warnings
--no-cp932-tunnel             require direct CP932 encoding (data-layer patch)
--strict                      treat empty translations as errors (default: warning)
--max-ratio 2.0               length-ratio warning threshold
--mark 「                     repeatable; override recognition marks
--ruby-open ≪ --ruby-mid ／ --ruby-close ≫   override profile ruby markers
--two-part-separator ／       override the profile two-part separator
```

Recognition marks, ruby markers, and the two-part separator come from
`meta.text_pipeline` (written by `yu-cli export --text-profile`), falling back
to `meta.character_marks` for marks. There are **no built-in default
markers**: if the profile is absent, those semantic checks are skipped and the
validator warns. CLI flags are explicit overrides for a profile that is missing
or wrong—fix the profile first when possible.

Fix every **ERROR**. Warnings are decisions you must explain:

- empty translation (original kept);
- speaker prefix not found in the character glossary;
- length ratio outside bounds;
- character translation missing a bracket mark.

## 6. Report

Return a short summary:

```text
characters translated: N/M
choices translated: N/M
literals translated: N/M (display/message only)
text translated: N/M (word X, scenario Y)
glossary: N names (cn/tw)
validator: 0 errors, K warnings (list the important ones)
codec: gbk (cn) / big5 (tw) / cp949 (ko) / cp1252 (es/western) / cp932 (runtime tunnel)
yusub: <out-dir>/translate.yusub (N bytes, packed with --patch <mode>)  # only if precompiled
```

## 7. Common mistakes

- Editing `key`, `meta`, `codec`, or coordinates → breaks the importer/hook.
- Editing/patching `.yusub` directly, or forgetting to re-pack after editing
  `translate.json` → the runtime keeps loading stale bytes; always edit JSON, validate,
  then `yu-cli pack-translation`.
- Packing `.yusub` with a different `--patch`/display codec than runtime → hard codec
  mismatch (or wrong pre-encoded bytes); align `--patch` on both sides and repack.
- Translating `【】`/`「」` marks or dropping them → speaker/name parsing breaks.
- Using two different Chinese names for the same `match` match string → breaks
  the line-prefix match (`es.CHAR.NAME.SEARCH`), not just consistency.
- Collapsing a two-part name prefix (e.g. `？？？／叶`) to the left segment → the name plate
  stays empty and the prefix leaks into the body.
- Using `name_translation` (name-window display) as the line prefix instead of
  `match_translation` (match string) → same failure.
- Dropping or rewriting ruby markers (`≪…／…≫` → plain text/`《》`) → the reading
  disappears silently; `es.TX.RUBY.CHK` only recognizes the configured markers.
- Mixing Simplified into `tw` or Traditional into `cn`.
- Mixing half-width ASCII into a full-width UI label (breaks fixed-cell centering).
- Translating internal IDs (`■SAVE`, `■Page01`, layer/asset names) instead of
  display labels.
- Writing emoji/rare CJK that the target codec cannot encode (validator catches;
  CP932 runtime tunnel has a finite carrier space).
- Merging two `scenario` entries with the same `line` but different `seq` → the
  line-level importer sees a shifted array.
- “Improving” the source text instead of translating it.

## References

- `references/schema.md` — full `translate.json` field and key specification.
- `references/style-guide.md` — worked examples for names, speakers, control
  tokens, and codec pitfalls.
- `references/text-pipeline-profile.md` — per-game `text_pipeline` profile:
  fields, static generation rules, graceful degradation.
- `references/profile-generation.zh.md` — 中文版 profile 生成/模板改造步骤
  （含 AI 提示词与常见失败）。
- `references/eris-profile.template.json` — blank ERIS profile template.
- `references/eris-profile.example.json` — filled ERIS example (not
  authoritative; verify against the game data).
- `scripts/validate_translate.py` — structural + glossary + codec validator
  (Python 3, stdlib only; validates `translate.json`, not `.yusub`).
- `docs/formats/yusub.md` — repository spec for the precompiled `.yusub` runtime
  format (`yu-cli pack-translation`, codec rules, error codes).
