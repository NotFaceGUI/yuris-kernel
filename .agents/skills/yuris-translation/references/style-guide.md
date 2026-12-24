# Translation style guide (YU-RIS)

This is the working style for `translate.json`. It is intentionally concrete; when
the user's project glossary or style sheet conflicts, the user's sheet wins.

## Target variants

| `variant` | Language | Typical codec | Punctuation |
|---|---|---|---|
| `cn` | Simplified Chinese | `gbk` | full-width `，。！？` |
| `tw` | Traditional Chinese | `big5` | full-width `，。！？` |
| `base` | original (usually Japanese) | `cp932` | keep source style |

Do not mix Simplified into `tw` or Traditional into `cn`. If a `cn` line contains
Traditional-only glyphs (or vice versa), fix the variant, not the codec.

## Character names (角色统一)

Build the glossary first and never deviate:

```text
base: Big Sister  -> 大姐姐 (cn) / 大姊姊 (tw)
base: 優理        -> 优理   (cn) / 優理   (tw)
```

Rules with examples:

| Source | Good `cn` | Bad |
|---|---|---|
| `【優理】` | `【优理】` | `优理` (marks dropped) |
| `優理「あ、こんにちは……」` | `优理「啊，你好……」` | `優理「啊，你好……」` (name not localized) |
| `【Big Sister】「……」` | `【大姐姐】「……」` | `【Big Sister】「……」` (untranslated name) |
| `【大姊姊】` (tw source) | `【大姊姊】` | `【大姐姐】` (wrong variant) |
| `？？？／叶「……」` | `？？？／叶「……」` | `？？？「……」` (true-name segment dropped) |

- `match` is the **match string**: the exact prefix before the recognition mark
  in dialogue lines. `match_translation` must stay identical to the prefix you
  write in every `text` line of that speaker.
- `name` is the **name-window display string**; it does not participate in
  matching. Translate it independently.
- If `match == name`, translate both fields to the same string.
- If `match` is a two-part name (e.g. `？？？／叶`), keep `／` and both
  segments in `match_translation`; translate `name_translation` as the left
  segment shown on the name plate (`？？？`).
- If `name` is empty (name plate uses a CG/variable), leave `name_translation`
  empty; never put an asset path there.
- If `match` has an honorific (`優理ちゃん`), translate the honorific once and
  keep it in `match_translation`; `name_translation` stays the bare name.
- When a speaker is not in `characters`, write the chosen spelling in a sidecar
  `glossary.md`; use exactly that spelling in every line.

## Plot text

### Speaker prefix

Keep the prefix structure and translate only its words:

```text
source: 【優理】「そんなことないよ」
cn:     【优理】「才没有那种事呢」
tw:     【優理】「才沒有那種事呢」
```

If the source uses `名字「…」` without `【】`, keep that style:

```text
source: 優理「そんなことないよ」
cn:     优理「才没有那种事呢」
```

Two-part prefixes keep the true-name segment:

```text
source: ？？？／叶「……そういうことか」
cn:     ？？？／叶「……原来是这样」
bad:    ？？？「……原来是这样」        (true name dropped -> match fails)
```

Never move the speaker into the dialogue or add a speaker where none exists.

### Ruby (ルビ)

Ruby is a script-layer feature of the game's `es_Text.yst`; the markers and the
reading are plain text in the line. Keep the notation exactly:

```text
source: ≪叶／かなえ≫と≪恵輔／けいすけ≫だ。
cn:     ≪叶／yè≫和≪惠辅／huì fǔ≫。
bad:    叶和惠辅。                    (markers dropped, reading lost)
bad:    《叶／かなえ》と…              (marker changed)
```

- Keep the opening/middle/closing characters the source uses (commonly
  `≪`, `／`, `≫`); do not substitute `《》`, `«»`, parentheses, or spaces.
- Translate both the base text and the reading inside the markers. A reading
  may stay Japanese (furigana), become Chinese, pinyin, or romaji; the engine
  does not require kana. Keep it short: the renderer assumes each ruby
  character uses the configured ruby width, so long or half-width readings can
  look spaced out or overlap. Chinese readings use the CP932 tunnel; pinyin is
  directly encodable.
- One line may contain several ruby spans; keep them in the same order.
- If the user explicitly wants plain text, flatten the ruby and record that
  decision; the engine will not warn about missing markers.

### Control tokens

Preserve every token exactly, in the same order:

| Source fragment | Must appear in translation |
|---|---|
| `\n`, `\r`, `\t` | same escape |
| `%s`, `%d`, `%02d` | same specifier |
| `$NAME`, `$123` | same reference |
| `\C`, `\R`-style single-letter escapes | same escape |

Example:

```text
source: 名前は%02d番です\n$PLAYER_NAME
good:   名字是%02d号\n$PLAYER_NAME
bad:    名字是2号\n玩家名        (token changed)
```

### Line boundaries

- One entry = one displayed line. Do not merge two `scenario` entries even if
  they form one sentence; translate each as a coherent fragment.
- Do not split one entry into multiple lines unless the source already contains
  a newline token.
- If a sentence spans entries, use the neighboring entries for context, then
  produce translations that read in sequence.

### Length and layout

The game lays out text by character width. Long translations overflow the text
box, especially in `WORD` lines with a fixed window.

- Aim for ≤ 1.5× the source character count.
- > 2× is reported by the validator; rewrite shorter or split at a natural
  punctuation point (but keep one entry = one line).
- Do not pad short lines with spaces or decorative characters.

### Fixed-cell UI width (buttons / choices)

YU-RIS select menus and button labels are laid out by full-width character
cells. If the source label is all full-width, keep the translation all
full-width; do not introduce half-width ASCII letters, digits, or spaces.

```text
source: Ｅ－ｍｏｔｅ機能紹介
good:   Ｅ－ｍｏｔｅ功能介绍
bad:    E-mote 功能介绍      (half-width E-mote + space -> off-center)

source: β４機能紹介
good:   β４功能介绍
bad:    β4 功能介绍
```

- Only apply this to UI labels (`choices`, `es.BT.NAME.SET`, `DIALOG`/`MENU`
  captions). Ordinary dialogue may use normal half-width Latin/digits.
- Prefer removing a space over keeping a half-width space. Full-width space is
  acceptable if the layout needs separation.
- The validator warns when a full-width source label gains half-width ASCII.
- Internal IDs (`■SAVE`, `■Page01`, layer/asset names) are not UI prose; leave
  them untouched.

### Tone and terminology

- Translate meaning, not word order. Keep the character's voice: rough/refined,
  polite/casual, childish/mature.
- Keep recurring terms (places, organizations, skills, items) identical across
  the whole file; add them to the sidecar glossary if they are not characters.
- SFX/onomatopoeia: use a Chinese equivalent of similar length; keep recurring
  SFX consistent.
- Numbers, dates, counters: follow Chinese conventions unless a token must stay
  verbatim (see control tokens).
- Adult content: faithful, plain translation; no censorship unless requested.

## Encoding pitfalls

`translate.json` is UTF-8, but the game entry has a `codec`:

- `gbk` — Simplified Chinese. Avoid Traditional-only glyphs and rare CJK ext-B+
  characters; check with `text.encode("gbk")`.
- `big5` — Traditional Chinese. Avoid Simplified-only forms, emoji, and rare
  characters; check with `text.encode("big5")`.
- `cp932` — Japanese Shift-JIS. The runtime loader can encode Chinese directly
  where CP932 supports it and allocate new SJIS tunnel codes for the rest
  (extending the game's `sjis_ext.bin`). A CP932 project is therefore valid for
  a runtime-hook translation; a data-layer rewrite is limited to the existing
  table (`--no-cp932-tunnel` in the validator).
- `sjis_ext.bin` (`meta.text_tunnel: true`) keeps its existing mappings; the
  runtime loader appends new characters on top.
- A precompiled `.yusub` freezes these same encoding/tunnel decisions at pack time:
  use the same `--patch`/display codec for `yu-cli pack-translation` and runtime,
  and re-pack after every translation edit. The merged tunnel table is embedded, so
  the runtime does not need a separate `sjis_ext.bin`.

The validator reports the first unencodable character per entry. Fix the wording
or switch the project's codec route; never change the `codec` field.

## Duplicates and recurring lines

The same source line can appear under several keys (different scenes/scripts).
Translate them consistently:

- Prefer reusing the earlier translation for identical source text.
- If context changes the meaning, translate per scene but keep names and terms
  from the glossary.
- Never leave one duplicate translated and another empty unless you explain why.

## Quick self-check before writing back

- [ ] Every `characters` entry has non-empty `name_translation` (and
      `match_translation` if `match` is non-empty).
- [ ] `match_translation` keeps the original bracket pair.
- [ ] Two-part names keep `／` and both segments in `match_translation`.
- [ ] Every speaker prefix uses the glossary's `match_translation`, not
      `name_translation`.
- [ ] Ruby `≪表記／読み≫` spans keep their markers, separator, and order.
- [ ] Control tokens match the source (validator checks the multiset).
- [ ] No line merged/split; no new newline unless the source had one.
- [ ] No Simplified in `tw`, no Traditional in `cn`.
- [ ] Full-width UI labels stayed full-width (no half-width `E-mote`, digits, or spaces).
- [ ] Internal IDs (`■SAVE`, `■Page01`, layer/asset names) were not translated.
- [ ] Validator: 0 errors; every warning explained.
