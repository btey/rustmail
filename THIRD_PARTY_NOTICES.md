# Third-party notices

Rustmail contains third-party open-source software. The source and binary
forms remain subject to the licenses and copyright notices of their respective
authors.

## Slint

Slint 1.18 is copyright © SixtyFPS GmbH and Slint contributors. Rustmail
uses Slint under the `GPL-3.0-only` option offered by the Slint crates. The
license text is in [`LICENSES/GPL-3.0-only.txt`](LICENSES/GPL-3.0-only.txt), and
the upstream source is <https://github.com/slint-ui/slint>.

## Blitz

The locally patched `blitz-dom` and `blitz-paint` crates originate from the
DioxusLabs Blitz project and are used under their `Apache-2.0` option. The
license text is in [`LICENSES/Apache-2.0.txt`](LICENSES/Apache-2.0.txt), and the
upstream source is <https://github.com/DioxusLabs/blitz>. The pinned release,
checksums, and patch order are recorded in
[`upstream.toml`](patches/blitz/upstream.toml) and
[`series`](patches/blitz/series).

## Parley emoji presentation

Blitz uses upstream Parley 0.14.0; Slint still uses locally patched Parley
0.11.1. Both are used under the Apache-2.0 option. The `parley_emoji`
sequence detector includes the fix from
[Parley PR #811](https://github.com/linebender/parley/pull/811), based on
[Christian Hansen's c-emoji](https://github.com/chansen/c-emoji), and is
licensed under MIT. Its copyright and license are included in
[`LICENSES/Parley-Emoji-MIT.txt`](LICENSES/Parley-Emoji-MIT.txt).
Published packages and checksums are pinned in `Cargo.lock`. The backport
retained for Slint is documented in [`patches/parley/README.md`](patches/parley/README.md).

## Candle

The optional CPU embedding runtime uses Candle under Apache-2.0. The locally
patched `candle-core` 0.11.0 retains its upstream license in
[`crates/candle-core/LICENSE`](crates/candle-core/LICENSE). Its ZIP 9 adaptation,
source checksum, and removal condition are documented in
[`patches/candle/README.md`](patches/candle/README.md).

## Spell checking

The composer's spell checker uses [spellbook](https://github.com/helix-editor/spellbook)
0.4.2, a Rust port of Hunspell, under MPL-2.0 (which names the AGPL as a
compatible license). It is the unmodified crates.io release; Rustmail ships no
dictionaries and reads the Hunspell dictionaries installed on the computer.

## Encrypted profile

The optional profile encryption uses [SQLCipher](https://www.zetetic.net/sqlcipher/)
(BSD-style license, Copyright Zetetic LLC) and [OpenSSL](https://www.openssl.org/)
(Apache-2.0), both built from the sources shipped by the `libsqlite3-sys` and
`openssl-src` crates. File sealing and key derivation use the RustCrypto
`argon2`, `chacha20poly1305` and `hkdf` crates under their Apache-2.0 option.
The recovery key uses the RustCrypto `ml-kem` crate (Apache-2.0 option) and
`x25519-dalek` with `curve25519-dalek` (BSD-3-Clause, Copyright isis agora
lovecruft, Henry de Valence and contributors).

SQLCipher's license requires this notice:

> Copyright (c) 2008-2023, ZETETIC LLC. All rights reserved.
>
> Redistribution and use in source and binary forms, with or without
> modification, are permitted provided that the following conditions are met:
> redistributions of source code must retain the above copyright notice, this
> list of conditions and the following disclaimer; redistributions in binary
> form must reproduce the above copyright notice, this list of conditions and
> the following disclaimer in the documentation and/or other materials provided
> with the distribution; neither the name of the ZETETIC LLC nor the names of
> its contributors may be used to endorse or promote products derived from this
> software without specific prior written permission.
>
> THIS SOFTWARE IS PROVIDED BY ZETETIC LLC "AS IS" AND ANY EXPRESS OR IMPLIED
> WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED WARRANTIES OF
> MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO
> EVENT SHALL ZETETIC LLC BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
> SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
> PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR PROFITS; OR
> BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER
> IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE)
> ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF ADVISED OF THE
> POSSIBILITY OF SUCH DAMAGE.

## Reader integration dependencies

The reader integration uses these Rust packages under their Apache-2.0
license option. Their source distributions retain the authors' copyright
notices and license texts; the Apache-2.0 license is also included in
[`LICENSES/Apache-2.0.txt`](LICENSES/Apache-2.0.txt).

| Package | Locked version | Upstream source | Purpose |
| --- | --- | --- | --- |
| arboard | 3.6.1 | [1Password/arboard](https://github.com/1Password/arboard) | Desktop HTML and primary-selection clipboard |
| html5ever | 0.40.1 | [servo/html5ever](https://github.com/servo/html5ever) | HTML preflight and export tokenization |
| idna | 1.1.0 | [servo/rust-url](https://github.com/servo/rust-url/) | Decoding internationalized domains for sender warnings |
| unicode-segmentation | 1.13.3 | [unicode-rs/unicode-segmentation](https://github.com/unicode-rs/unicode-segmentation) | Unicode word selection |
| percent-encoding | 2.3.2 | [servo/rust-url](https://github.com/servo/rust-url/) | Fragment and mailto decoding |
| base64 | 0.22.1 | [marshallpierce/rust-base64](https://github.com/marshallpierce/rust-base64) | Export CSP hash encoding |
| jpeg-decoder | 0.3.2 | [image-rs/jpeg-decoder](https://github.com/image-rs/jpeg-decoder) | Bounded native JPEG downsampling for email images |

## PDF preview

Desktop, Android, and iOS packages include a non-V8 PDFium runtime from
[bblanchon/pdfium-binaries](https://github.com/bblanchon/pdfium-binaries), built
from [PDFium](https://pdfium.googlesource.com/pdfium/). The selected release and
per-platform SHA-256 digests are pinned in `scripts/stage-pdfium.py`. Every
package retains the archive's `LICENSE`, complete `licenses/` directory, and
build provenance under `pdfium-licenses` beside the private desktop library,
Android assets at `licenses/PDFium`, and iOS bundle resources at `Licenses/PDFium`.
PDFium's third-party components retain their respective licenses.

The Rust interface is [pdfium-render](https://github.com/ajrcarey/pdfium-render)
0.9.4, used under its Apache-2.0 option. Linux process restrictions use
[Landlock](https://github.com/landlock-lsm/rust-landlock) and
[seccompiler](https://github.com/rust-vmm/seccompiler), under their Apache-2.0
options. Rust package versions and source checksums are recorded in `Cargo.lock`.

## Lucide Icons

The original SVG inputs in `ui/icons/lucide/sources` are sourced from
[Lucide](https://lucide.dev) Static 1.46.0. The displayed outlines in
`ui/icons/lucide/outline` preserve that geometry with an adjusted stroke weight.
The active and sidebar variants in `ui/icons/lucide/filled` are modifications
created for Rustmail from the same 24px Lucide geometry. Lucide is licensed
under the ISC License, with Feather-derived icons covered by the MIT License.
Both notices are retained in `ui/icons/lucide/LICENSE`. Source mappings are
recorded in `ui/icons/lucide/sources.json` and `ui/icons/lucide/solid_recipes.py`.

## Inter and JetBrains Mono

The bundled Inter and JetBrains Mono NL fonts are distributed under the SIL
Open Font License 1.1. Their licenses, provenance, and checksums are retained in
[`resources/fonts/inter`](resources/fonts/inter) and
[`resources/fonts/jetbrains-mono`](resources/fonts/jetbrains-mono).

## Noto Emoji

The bundled Noto Emoji font is distributed under the SIL Open Font License
1.1. Its license, provenance, and checksum are retained in
[`resources/fonts/noto-emoji`](resources/fonts/noto-emoji).

Renderer regression tests also use a subset of Noto Color Emoji under SIL OFL
1.1. Its license and reproduction instructions are retained in
[`resources/test-fonts`](resources/test-fonts).

## Android instrumentation tests

Device tests use AndroidX Test Runner 1.7.0 and AndroidX Test JUnit 1.3.0
from [android/android-test](https://github.com/android/android-test), under
Apache-2.0. The license text is included in
[`LICENSES/Apache-2.0.txt`](LICENSES/Apache-2.0.txt). These dependencies are
included only in the test APK, not the application APK.

## Screenshot examples

The fictional screenshot fixture uses real public sender domains so the same
favicon service used by the application can demonstrate sender recognition.
Third-party names and marks belong to their respective owners. Their appearance
does not imply affiliation, sponsorship, or endorsement.

Additional Rust dependencies are identified in `Cargo.lock` and retain the
license terms supplied by their upstream packages.
