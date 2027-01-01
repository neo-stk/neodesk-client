# Third-party notices

The packages carry `THIRD-PARTY-LICENSES.txt`: NeoDesk's licence and the texts of
the Rust crates, the Rust standard library, native libraries, Flutter packages,
fonts, drivers and the MSI's libraries in them.
Settings, About, View license opens it. The build makes it with
`scripts/licences.py`, which fails on a part without a known licence.

Fonts and pictures from other projects that NeoDesk Desktop and NeoDesk
Companion ship, with their licenses. The license texts are next to the files.

| What | Files | License |
|---|---|---|
| Material Symbols Outlined (Google), version 2.978, static subsets at weight 400, grade 0, optical size 20; source commit, glyph list and hashes in `MaterialSymbols-VERSION.txt` | `flutter/assets/fonts/NdSymbols.ttf`, `NdSymbolsFilled.ttf` | Apache License 2.0, `flutter/assets/fonts/MaterialSymbols-LICENSE.txt` |
| IBM Plex Sans and IBM Plex Mono (IBM) | `flutter/assets/fonts/IBMPlex*.ttf` | SIL Open Font License 1.1, `flutter/assets/fonts/IBMPlex-OFL.txt` |
| Funnel Display | `flutter/assets/fonts/FunnelDisplay-*.ttf` | SIL Open Font License 1.1, `flutter/assets/fonts/FunnelDisplay-OFL.txt` |
| Twemoji flags (Twitter) | `flutter/assets/flags/*.svg` | CC BY 4.0 |
| Phosphor operating system marks | `flutter/assets/nd-os-*.svg` | MIT |

`flutter/tool/build_symbols.py` rebuilds the Material Symbols subsets from
`flutter/tool/nd_symbols.txt` and rewrites the version file.
