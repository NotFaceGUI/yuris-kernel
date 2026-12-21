# 第三方许可证文本

本目录保存依赖清单中出现的许可证全文或模板，随发行产物一并分发。来源为对应
crate 发行包或第三方组件源码包内的许可文件，未做实质修改。

- `MIT` / `BSD-2-Clause` / `BSD-3-Clause` / `ISC` / `Zlib` / `0BSD` 的版权行
  以 `<copyright holders>` 占位；各 crate 的实际版权行见根目录
  [`THIRD-PARTY-NOTICES.md`](../../THIRD-PARTY-NOTICES.md) 的「版权声明」。
- `Unlicense` 与 `LicenseRef-NSL-1.0` 未单独收录：依赖中它们均为 `OR` 选项，
  本项目按 MIT / GPL-3.0-or-later 选项使用。
- `Apache-2.0-WITH-LLVM-exception.txt` 同时包含 Apache-2.0 正文与 LLVM 例外条款。
- `third_party/freetype-sys/` 捆绑的 FreeType 2 采用 FTL-1.1 / GPL-2.0-or-later
  双许可，本项目按 FTL-1.1 选项使用；`FTL.txt`、`FreeType-LICENSE.TXT` 取自
  其 `freetype2/docs/FTL.TXT` 与 `freetype2/LICENSE.TXT`。同目录捆绑的 libpng
  许可全文见 `Libpng.txt`；`freetype-sys` 包装层为 MIT。
- `LGPL-2.1.txt` 与 `FFmpeg-LICENSE.md` 取自 FFmpeg 7.1.1 源码包
  （`COPYING.LGPLv2.1`、`LICENSE.md`），用于 Android 产物静态链接的 FFmpeg
  组件（LGPL-2.1-or-later，未启用 GPL 组件）。
- `yu-emote/` 子模块（含内嵌 Serica，整体 GPL-3.0-or-later）的完整许可文本与
  第三方声明见子模块内 `LICENSE-GPL-3.0`、`LICENSE-APACHE`、`LICENSE-MIT`、
  `LICENSE-MPL-2.0` 与 `NOTICE`；其中 GPL-3.0 正文与本仓库根目录 `LICENSE`
  相同，Apache-2.0 / MIT / BSD-3-Clause 文本见本目录。
- 完整依赖清单、上游 NOTICE 文件与生成方式见
  [`THIRD-PARTY-NOTICES.md`](../../THIRD-PARTY-NOTICES.md)。
