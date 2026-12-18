# Third-party notices

SearchForm itself is released under the MIT License (`LICENSE`, beside this file).

`SearchForm.exe` is built from these Rust crates, each used under its MIT licence (they are dual-licensed MIT OR
Apache-2.0 unless noted). Crates used only while building (serde_derive, syn, quote, proc-macro2, unicode-ident,
embed-resource) are not part of the program.

| Crate | Version | Licence | Source |
|-------|---------|---------|--------|
| windows, windows-core, windows-sys, windows-link, windows-result, windows-strings, windows-numerics, windows-collections, windows-future, windows-reference, windows-threading, windows-time | 0.101.0 | MIT OR Apache-2.0, Copyright (c) Microsoft Corporation | <https://github.com/microsoft/windows-rs> |
| rayon, rayon-core | 1.12.0, 1.13.0 | MIT OR Apache-2.0 | <https://github.com/rayon-rs/rayon> |
| crossbeam-deque, crossbeam-epoch, crossbeam-utils | 0.8.8, 0.9.21, 0.8.23 | MIT OR Apache-2.0 | <https://github.com/crossbeam-rs/crossbeam> |
| either | 1.19.0 | MIT OR Apache-2.0 | <https://github.com/rayon-rs/either> |
| regex, regex-automata, regex-syntax | 1.13.2, 0.4.19, 0.8.12 | MIT OR Apache-2.0 | <https://github.com/rust-lang/regex> |
| aho-corasick | 1.1.5 | Unlicense OR MIT | <https://github.com/BurntSushi/aho-corasick> |
| memchr | 2.8.4 | Unlicense OR MIT | <https://github.com/BurntSushi/memchr> |
| serde, serde_core | 1.0.230 | MIT OR Apache-2.0 | <https://github.com/serde-rs/serde> |
| serde_json | 1.0.157 | MIT OR Apache-2.0 | <https://github.com/serde-rs/json> |
| itoa | 1.0.19 | MIT OR Apache-2.0 | <https://github.com/dtolnay/itoa> |
| zmij | 1.0.23 | MIT | <https://github.com/dtolnay/zmij> |

## The MIT licence of those crates

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the Software without restriction, including without limitation the
rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the
Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE
WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## Everything's IPC

SearchForm answers the window-message IPC of voidtools' Everything so tools written for Everything can search it.
The protocol's layout (`EVERYTHING_IPC_QUERY2`, `EVERYTHING_IPC_LIST2`, request and sort numbers) follows the
Everything SDK as documented by voidtools and as implemented in Chaoses-Ib's ib-everything (MIT,
<https://github.com/Chaoses-Ib/ib-everything>). No code from either is included. "Everything" is voidtools' product;
SearchForm is not affiliated with it.

## Icons

The app icon is SearchForm's own (`scripts\make-icon.ps1` draws it). File icons in the results come from Windows.
