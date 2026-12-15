# Third-Party Notices and Attribution

This document contains attribution notices, license texts, and trademark disclosures for third-party works, embedded font software, statically linked libraries, and product brand assets included in or referenced by `agent-wrapped`.

---

## 1. Upstream Wrapped Lineage

`agent-wrapped` is a standalone native Rust implementation inspired by and compatible with the visual card layout and usage metrics established by the following open-source projects:

- [`numman-ali/cc-wrapped`](https://github.com/numman-ali/cc-wrapped) and [`numman-ali/codex-wrapped`](https://github.com/numman-ali/codex-wrapped) by Numman Ali
- [`xiaoqianWX/cc-wrapped-noyrlimit`](https://github.com/xiaoqianWX/cc-wrapped-noyrlimit) and [`xiaoqianWX/codex-wrapped-noyrlimit`](https://github.com/xiaoqianWX/codex-wrapped-noyrlimit)
- [`moddi3/opencode-wrapped`](https://github.com/moddi3/opencode-wrapped)
- [`ryoppippi/ccusage`](https://github.com/ryoppippi/ccusage)

### Upstream MIT License Notice

```text
MIT License

Copyright (c) 2025 Numman Ali

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

---

## 2. Embedded Font Software (IBM Plex Mono)

The native executables embed the `IBM Plex Mono` font files (`IBMPlexMono-Regular.ttf`, `IBMPlexMono-Medium.ttf`, and `IBMPlexMono-Bold.ttf`) for local PNG card rendering. `IBM Plex Mono` is governed exclusively by the SIL Open Font License, Version 1.1.

```text
Copyright (c) 2017 IBM Corp. with Reserved Font Name "Plex"

This Font Software is licensed under the SIL Open Font License, Version 1.1.

This license is copied below, and is also available with a FAQ at: http://scripts.sil.org/OFL


-----------------------------------------------------------
SIL OPEN FONT LICENSE Version 1.1 - 26 February 2007
-----------------------------------------------------------

PREAMBLE
The goals of the Open Font License (OFL) are to stimulate worldwide
development of collaborative font projects, to support the font creation
efforts of academic and linguistic communities, and to provide a free and
open framework in which fonts may be shared and improved in partnership
with others.

The OFL allows the licensed fonts to be used, studied, modified and
redistributed freely as long as they are not sold by themselves. The
fonts, including any derivative works, can be bundled, embedded, 
redistributed and/or sold with any software provided that any reserved
names are not used by derivative works. The fonts and derivatives,
however, cannot be released under any other type of license. The
requirement for fonts to remain under this license does not apply
to any document created using the fonts or their derivatives.

DEFINITIONS
"Font Software" refers to the set of files released by the Copyright
Holder(s) under this license and clearly marked as such. This may
include source files, build scripts and documentation.

"Reserved Font Name" refers to any names specified as such after the
copyright statement(s).

"Original Version" refers to the collection of Font Software components as
distributed by the Copyright Holder(s).

"Modified Version" refers to any derivative made by adding to, deleting,
or substituting -- in part or in whole -- any of the components of the
Original Version, by changing formats or by porting the Font Software to a
new environment.

"Author" refers to any designer, engineer, programmer, technical
writer or other person who contributed to the Font Software.

PERMISSION & CONDITIONS
Permission is hereby granted, free of charge, to any person obtaining
a copy of the Font Software, to use, study, copy, merge, embed, modify,
redistribute, and sell modified and unmodified copies of the Font
Software, subject to the following conditions:

1) Neither the Font Software nor any of its individual components,
in Original or Modified Versions, may be sold by itself.

2) Original or Modified Versions of the Font Software may be bundled,
redistributed and/or sold with any software, provided that each copy
contains the above copyright notice and this license. These can be
included either as stand-alone text files, human-readable headers or
in the appropriate machine-readable metadata fields within text or
binary files as long as those fields can be easily viewed by the user.

3) No Modified Version of the Font Software may use the Reserved Font
Name(s) unless explicit written permission is granted by the corresponding
Copyright Holder. This restriction only applies to the primary font name as
presented to the users.

4) The name(s) of the Copyright Holder(s) or the Author(s) of the Font
Software shall not be used to promote, endorse or advertise any
Modified Version, except to acknowledge the contribution(s) of the
Copyright Holder(s) and the Author(s) or with their explicit written
permission.

5) The Font Software, modified or unmodified, in part or in whole,
must be distributed entirely under this license, and must not be
distributed under any other license. The requirement for fonts to
remain under this license does not apply to any document created
using the Font Software.

TERMINATION
This license becomes null and void if any of the above conditions are
not met.

DISCLAIMER
THE FONT SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO ANY WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT
OF COPYRIGHT, PATENT, TRADEMARK, OR OTHER RIGHT. IN NO EVENT SHALL THE
COPYRIGHT HOLDER BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
INCLUDING ANY GENERAL, SPECIAL, INDIRECT, INCIDENTAL, OR CONSEQUENTIAL
DAMAGES, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF THE USE OR INABILITY TO USE THE FONT SOFTWARE OR FROM
OTHER DEALINGS IN THE FONT SOFTWARE.
```

---

## 3. Rust Crates and Bundled C Libraries

These notices cover the original Windows x64 executable and the applicable components of native builds for Windows, Linux, and macOS. The cross-platform npm launcher uses Node.js built-in modules. Each native package contains the executable for one target.

### 3.1 `tiny-skia` (0.11.4) and `tiny-skia-path` (0.11.4) - BSD-3-Clause

```text
Copyright (c) 2011 Google Inc. All rights reserved.
Copyright (c) 2020 Yevhenii Reizner All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

  * Redistributions of source code must retain the above copyright
    notice, this list of conditions and the following disclaimer.

  * Redistributions in binary form must reproduce the above copyright
    notice, this list of conditions and the following disclaimer in
    the documentation and/or other materials provided with the
    distribution.

  * Neither the name of the copyright holder nor the names of its
    contributors may be used to endorse or promote products derived
    from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

### 3.2 `zstd` (0.13.6), `zstd-safe` (7.4.2), and `zstd-sys` (`2.2.0+zstd.1.6.0` / `libzstd` 1.6.0) - BSD-3-Clause and BSD-2-Clause

#### `zstd` Rust Bindings (BSD-3-Clause)

```text
BSD 3-Clause License

Copyright (c) 2026, Alexandre Bury

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its
   contributors may be used to endorse or promote products derived from
   this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

#### Zstandard C Library and Generated Bindings (`libzstd`, BSD-3-Clause)

```text
BSD License

For Zstandard software

Copyright (c) Meta Platforms, Inc. and affiliates. All rights reserved.

Redistribution and use in source and binary forms, with or without modification,
are permitted provided that the following conditions are met:

 * Redistributions of source code must retain the above copyright notice, this
   list of conditions and the following disclaimer.

 * Redistributions in binary form must reproduce the above copyright notice,
   this list of conditions and the following disclaimer in the documentation
   and/or other materials provided with the distribution.

 * Neither the name Facebook, nor Meta, nor the names of its contributors may
   be used to endorse or promote products derived from this software without
   specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS" AND
ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE IMPLIED
WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE FOR
ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES
(INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES;
LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON
ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

#### Zstandard Legacy Format Decoders (BSD-2-Clause)

```text
BSD 2-Clause License

Copyright (C) 2013-2016, Yann Collet.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

    * Redistributions of source code must retain the above copyright
notice, this list of conditions and the following disclaimer.
    * Redistributions in binary form must reproduce the above
copyright notice, this list of conditions and the following disclaimer
in the documentation and/or other materials provided with the
distribution.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

### 3.3 `arrayref` (0.3.9) - BSD-2-Clause

```text
Copyright (c) 2015 David Roundy <roundyd@physics.oregonstate.edu>
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

1. Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the
   distribution.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

### 3.4 `rusqlite` (0.32.1), `libsqlite3-sys` (0.30.1), and Bundled SQLite

- **SQLite C Engine**: Dedicated to the Public Domain by the SQLite authors (`https://www.sqlite.org/copyright.html`).
- **`rusqlite` and `libsqlite3-sys`** (MIT License):

```text
Copyright (c) 2014-2021 The rusqlite developers

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.
```

### 3.5 `zlib-rs` (0.6.9) - Zlib License

```text
(C) 2024 Trifecta Tech Foundation 

This software is provided 'as-is', without any express or implied
warranty. In no event will the authors be held liable for any damages
arising from the use of this software.

Permission is granted to anyone to use this software for any purpose,
including commercial applications, and to alter it and redistribute it
freely, subject to the following restrictions:

1. The origin of this software must not be misrepresented; you must not
   claim that you wrote the original software. If you use this software
   in a product, an acknowledgment in the product documentation would be
   appreciated but is not required.

2. Altered source versions must be plainly marked as such, and must not be
   misrepresented as being the original software.

3. This notice may not be removed or altered from any source distribution.
```

### 3.6 Additional Permissive Rust Crates (MIT / Apache-2.0 / Unlicense)

The following versions are recorded in `Cargo.lock`. Some dependencies are platform-specific or used only at build time.

| Crate | Version | License |
|---|---|---|
| `base64` | `0.22.1` | `MIT OR Apache-2.0` |
| `clap`, `clap_builder` | `4.6.10` | `MIT OR Apache-2.0` |
| `clap_derive` | `4.6.9` | `MIT OR Apache-2.0` |
| `clap_lex` | `1.1.2` | `MIT OR Apache-2.0` |
| `fdeflate` | `0.3.7` | `MIT OR Apache-2.0` |
| `flate2` | `1.1.11` | `MIT OR Apache-2.0` |
| `libc` (Unix bindings) | `0.2.191` | `MIT OR Apache-2.0` |
| `memchr` | `2.8.4` | `Unlicense OR MIT` |
| `png` | `0.17.16` | `MIT OR Apache-2.0` |
| `rayon` (`rayon-core`) | `1.12.0` (`1.13.0`) | `MIT OR Apache-2.0` |
| `rustc-hash` | `2.1.4` | `Apache-2.0 OR MIT` |
| `serde` (`serde_core`, `serde_derive`) | `1.0.229` | `MIT OR Apache-2.0` |
| `serde_json` | `1.0.156` | `MIT OR Apache-2.0` |
| `sha2` | `0.10.9` | `MIT OR Apache-2.0` |
| `ttf-parser` | `0.25.1` | `MIT OR Apache-2.0` |
| `windows-sys` | `0.59.0`, `0.101.0` | `MIT OR Apache-2.0` |
| `windows-targets` | `0.52.6` | `MIT OR Apache-2.0` |
| `windows-link` | `0.101.0` | `MIT OR Apache-2.0` |

On Linux and macOS, the `libc` crate provides Rust bindings to the host system's C library. The npm packages do not bundle glibc.

`libc` (Copyright (c) The Rust Project Developers) uses the same MIT permission notice and disclaimer reproduced in section 3.4.

### 3.7 Additional Transitive Dependencies

These tables supplement sections 3.1 through 3.6. They cover the locked Cargo dependency trees for Windows x64, Linux x64 and arm64 with glibc, and macOS Intel and Apple Silicon. The target column records where a crate appears in the dependency tree. The final executable can omit unused code.

#### Normal dependencies

| Crate | Version | License in `Cargo.toml` | Targets |
|---|---|---|---|
| `adler2` | `2.0.1` | `0BSD OR MIT OR Apache-2.0` | All |
| `ahash` | `0.8.16` | `MIT OR Apache-2.0` | All |
| `anstream` | `1.0.1` | `MIT OR Apache-2.0` | All |
| `anstyle` | `1.0.15` | `MIT OR Apache-2.0` | All |
| `anstyle-parse` | `1.0.1` | `MIT OR Apache-2.0` | All |
| `anstyle-query` | `1.1.6` | `MIT OR Apache-2.0` | All |
| `anstyle-wincon` | `3.0.12` | `MIT OR Apache-2.0` | Windows x64 |
| `arrayvec` | `0.7.9` | `MIT OR Apache-2.0` | All |
| `bitflags` | `1.3.2` | `MIT/Apache-2.0` | All |
| `bitflags` | `2.13.2` | `MIT OR Apache-2.0` | All |
| `block-buffer` | `0.10.4` | `MIT OR Apache-2.0` | All |
| `bytemuck` | `1.25.2` | `Zlib OR Apache-2.0 OR MIT` | All |
| `cfg-if` | `1.0.5` | `MIT OR Apache-2.0` | All |
| `colorchoice` | `1.0.6` | `MIT OR Apache-2.0` | All |
| `cpufeatures` | `0.2.17` | `MIT OR Apache-2.0` | All |
| `crc32fast` | `1.5.6` | `MIT OR Apache-2.0` | All |
| `crossbeam-deque` | `0.8.8` | `MIT OR Apache-2.0` | All |
| `crossbeam-epoch` | `0.9.21` | `MIT OR Apache-2.0` | All |
| `crossbeam-utils` | `0.8.23` | `MIT OR Apache-2.0` | All |
| `crypto-common` | `0.1.7` | `MIT OR Apache-2.0` | All |
| `digest` | `0.10.7` | `MIT OR Apache-2.0` | All |
| `either` | `1.19.0` | `MIT OR Apache-2.0` | All |
| `fallible-iterator` | `0.3.0` | `MIT/Apache-2.0` | All |
| `fallible-streaming-iterator` | `0.1.9` | `MIT/Apache-2.0` | All |
| `generic-array` | `0.14.7` | `MIT` | All |
| `hashbrown` | `0.14.5` | `MIT OR Apache-2.0` | All |
| `hashlink` | `0.9.1` | `MIT OR Apache-2.0` | All |
| `is_terminal_polyfill` | `1.70.2` | `MIT OR Apache-2.0` | All |
| `itoa` | `1.0.19` | `MIT OR Apache-2.0` | All |
| `log` | `0.4.35` | `MIT OR Apache-2.0` | All |
| `miniz_oxide` | `0.8.9` | `MIT OR Zlib OR Apache-2.0` | All |
| `miniz_oxide` | `0.9.1` | `MIT OR Zlib OR Apache-2.0` | All |
| `once_cell` | `1.21.4` | `MIT OR Apache-2.0` | All |
| `once_cell_polyfill` | `1.70.2` | `MIT OR Apache-2.0` | Windows x64 |
| `simd-adler32` | `0.3.10` | `MIT` | All |
| `smallvec` | `1.16.6` | `MIT OR Apache-2.0` | All |
| `strict-num` | `0.1.1` | `MIT` | All |
| `strsim` | `0.11.1` | `MIT` | All |
| `typenum` | `1.20.1` | `MIT OR Apache-2.0` | All |
| `utf8parse` | `0.2.2` | `Apache-2.0 OR MIT` | All |
| `windows_x86_64_msvc` | `0.52.6` | `MIT OR Apache-2.0` | Windows x64 |
| `zerocopy` | `0.8.66` | `BSD-2-Clause OR Apache-2.0 OR MIT` | All |
| `zmij` | `1.0.23` | `MIT` | All |

#### Build dependencies and procedural macros

These crates appear only through build dependencies or procedural macros in the five target trees.

| Crate | Version | License in `Cargo.toml` | Targets |
|---|---|---|---|
| `cc` | `1.13.0` | `MIT OR Apache-2.0` | All |
| `find-msvc-tools` | `0.1.17` | `MIT OR Apache-2.0` | All |
| `getrandom` | `0.4.3` | `MIT OR Apache-2.0` | All |
| `heck` | `0.5.0` | `MIT OR Apache-2.0` | All |
| `jobserver` | `0.1.35` | `MIT OR Apache-2.0` | All |
| `pkg-config` | `0.3.34` | `MIT OR Apache-2.0` | All |
| `proc-macro2` | `1.0.107` | `MIT OR Apache-2.0` | All |
| `quote` | `1.0.47` | `MIT OR Apache-2.0` | All |
| `shlex` | `2.0.1` | `MIT OR Apache-2.0` | All |
| `syn` | `3.0.10` | `MIT OR Apache-2.0` | All |
| `unicode-ident` | `1.0.27` | `(MIT OR Apache-2.0) AND Unicode-3.0` | All |
| `vcpkg` | `0.2.15` | `MIT/Apache-2.0` | All |
| `version_check` | `0.9.5` | `MIT/Apache-2.0` | All |

### 3.8 MIT Notices for Sections 3.6 and 3.7

Where a crate offers alternative licenses, this section reproduces its MIT notice. The groups below share the MIT permission grant, conditions and disclaimer printed in section 3.4. Each group retains the attribution supplied in its own distribution. The `libc` attribution appears in section 3.6.

**`ahash`**

```text
Copyright (c) 2018 Tom Kaitchuck
```

**`anstream`, `anstyle`, `anstyle-parse`, `anstyle-query`, `anstyle-wincon`, `clap`, `clap_builder`, `clap_derive`, `clap_lex`, `colorchoice`, `is_terminal_polyfill`, `once_cell_polyfill`**

```text
Copyright (c) Individual contributors
```

**`arrayvec`**

```text
Copyright (c) Ulrik Sverdrup "bluss" 2015-2023
```

**`base64`**

```text
The MIT License (MIT)

Copyright (c) 2015 Alice Maz
```

**`bitflags`, `log`**

```text
Copyright (c) 2014 The Rust Project Developers
```

**`block-buffer`**

```text
Copyright (c) 2018-2019 The RustCrypto Project Developers
```

**`cc`, `cfg-if`, `find-msvc-tools`, `jobserver`, `pkg-config`**

```text
Copyright (c) 2014 Alex Crichton
```

**`cpufeatures`**

```text
Copyright (c) 2020-2025 The RustCrypto Project Developers
```

**`crc32fast`**

```text
MIT License

Copyright (c) 2018 Sam Rijs, Alex Crichton and contributors
```

**`crossbeam-deque`, `crossbeam-epoch`, `crossbeam-utils`**

```text
The MIT License (MIT)

Copyright (c) 2019 The Crossbeam Project Developers
```

**`crypto-common`**

```text
Copyright (c) 2021 RustCrypto Developers
```

**`digest`**

```text
Copyright (c) 2017 Artyom Pavlov
```

**`either`**

```text
Copyright (c) 2015
```

**`fallible-iterator`**

```text
Copyright (c) 2015 The rust-openssl-verify Developers
```

**`fallible-streaming-iterator`**

```text
Copyright (c) 2016 The fallible-streaming-iterator Developers
```

**`fdeflate`**

```text
MIT License
```

**`flate2`**

```text
Copyright (c) 2014-2026 Alex Crichton
```

**`generic-array`**

```text
The MIT License (MIT)

Copyright (c) 2015 Bartłomiej Kamiński
```

**`getrandom`**

```text
Copyright (c) 2018-2026 The rust-random Project Developers
Copyright (c) 2014 The Rust Project Developers
```

**`hashbrown`**

```text
Copyright (c) 2016 Amanieu d'Antras
```

**`hashlink`**

```text
This work is derived in part from the `linked-hash-map` crate, Copyright (c)
2015 The Rust Project Developers
```

**`heck`**

```text
Copyright (c) 2015 The Rust Project Developers
```

**`memchr`**

```text
The MIT License (MIT)

Copyright (c) 2015 Andrew Gallant
```

**`miniz_oxide`**

```text
MIT License

Copyright 2013-2014 RAD Game Tools and Valve Software
Copyright 2010-2014 Rich Geldreich and Tenacious Software LLC
Copyright (c) 2017 Frommi
Copyright (c) 2017-2024 oyvindln
```

**`png`**

```text
Copyright (c) 2015 nwin
```

**`rayon`, `rayon-core`**

```text
Copyright (c) 2010 The Rust Project Developers
```

**`sha2`**

```text
Copyright (c) 2006-2009 Graydon Hoare
Copyright (c) 2009-2013 Mozilla Foundation
Copyright (c) 2016 Artyom Pavlov
```

**`shlex`**

```text
The MIT License (MIT)

Copyright (c) 2015 Nicholas Allegra (comex).
```

**`simd-adler32`**

```text
MIT License

Copyright (c) [2021] [Marvin Countryman]
```

**`smallvec`**

```text
Copyright (c) 2018 The Servo Project Developers
```

**`strict-num`**

```text
Copyright (c) 2022 Yevhenii Reizner
```

**`strsim`**

```text
The MIT License (MIT)

Copyright (c) 2015 Danny Guo
Copyright (c) 2016 Titus Wormer <tituswormer@gmail.com>
Copyright (c) 2018 Akash Kurdekar
```

**`ttf-parser`**

```text
Copyright (c) 2018 Yevhenii Reizner
```

**`typenum`**

```text
The MIT License (MIT)

Copyright (c) 2014 Paho Lurie-Gregg
```

**`utf8parse`**

```text
Copyright (c) 2016 Joe Wilm
```

**`vcpkg`**

```text
Copyright (c) 2017 Jim McGrath
```

**`version_check`**

```text
The MIT License (MIT)
Copyright (c) 2017-2018 Sergio Benitez
```

**`windows_x86_64_msvc`, `windows-link`, `windows-sys`, `windows-targets`**

```text
    MIT License

    Copyright (c) Microsoft Corporation.
```

**`zerocopy`**

```text
Copyright 2023 The Fuchsia Authors
```

The MIT license files for `adler2`, `itoa`, `once_cell`, `proc-macro2`, `quote`, `rustc-hash`, `serde`, `serde_core`, `serde_derive`, `serde_json`, `syn`, `unicode-ident`, `zmij` begin directly with the permission grant in section 3.4.

#### `bytemuck` (1.25.2) - MIT

```text
MIT License

Copyright (c) 2019 Daniel "Lokathor" Gee.

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice (including the next paragraph) shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
```

#### `unicode-ident` (1.0.27) - Unicode-3.0

```text
UNICODE LICENSE V3

COPYRIGHT AND PERMISSION NOTICE

Copyright © 1991-2023 Unicode, Inc.

NOTICE TO USER: Carefully read the following legal agreement. BY
DOWNLOADING, INSTALLING, COPYING OR OTHERWISE USING DATA FILES, AND/OR
SOFTWARE, YOU UNEQUIVOCALLY ACCEPT, AND AGREE TO BE BOUND BY, ALL OF THE
TERMS AND CONDITIONS OF THIS AGREEMENT. IF YOU DO NOT AGREE, DO NOT
DOWNLOAD, INSTALL, COPY, DISTRIBUTE OR USE THE DATA FILES OR SOFTWARE.

Permission is hereby granted, free of charge, to any person obtaining a
copy of data files and any associated documentation (the "Data Files") or
software and any associated documentation (the "Software") to deal in the
Data Files or Software without restriction, including without limitation
the rights to use, copy, modify, merge, publish, distribute, and/or sell
copies of the Data Files or Software, and to permit persons to whom the
Data Files or Software are furnished to do so, provided that either (a)
this copyright and permission notice appear with all copies of the Data
Files or Software, or (b) this copyright and permission notice appear in
associated Documentation.

THE DATA FILES AND SOFTWARE ARE PROVIDED "AS IS", WITHOUT WARRANTY OF ANY
KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT OF
THIRD PARTY RIGHTS.

IN NO EVENT SHALL THE COPYRIGHT HOLDER OR HOLDERS INCLUDED IN THIS NOTICE
BE LIABLE FOR ANY CLAIM, OR ANY SPECIAL INDIRECT OR CONSEQUENTIAL DAMAGES,
OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS,
WHETHER IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION,
ARISING OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THE DATA
FILES OR SOFTWARE.

Except as contained in this notice, the name of a copyright holder shall
not be used in advertising or otherwise to promote the sale, use or other
dealings in these Data Files or Software without prior written
authorization of the copyright holder.
```

---

## 4. Trademarks and Brand Assets Disclaimer

- **Claude** and **Claude Code**, together with the Claude Code product mark (`assets/images/claude-code-logo.svg`), are trademarks and brand assets of **Anthropic, PBC**.
- **OpenAI** and **Codex**, together with the Codex product mark (`assets/images/codex-logo.png`), are trademarks and brand assets of **OpenAI**.
- **Google**, **Gemini**, and **Antigravity**, together with the Antigravity product mark (`assets/images/antigravity-logo.base64.txt`), are trademarks and brand assets of **Google LLC**.

All third-party names, logos, and brand assets remain the exclusive property of their respective owners. These marks are excluded from the repository MIT License and from any MIT sublicensing grant. They are rendered solely for factual product identification inside personal local usage statistics cards generated by the end user on their own computer.

`agent-wrapped` is an independent open-source utility and has no affiliation with, endorsement by, or sponsorship from Anthropic, PBC, OpenAI, or Google LLC.
