# Third-party notices

The capture queue, NTP/RTP timeline and latency behavior are based on GeoAtom/HomePodCast v1.2.3, revision `6bae8dc77cb4fdb72d9456ad55e4aa0ac3fc588d`. This Rust port retains the upstream MIT copyright and terms in [LICENSE](LICENSE). [HomePodCast v1.2.3](https://github.com/GeoAtom/HomePodCast/tree/v1.2.3)

The HAP and AirPlay realtime protocol implementations reference pyatv v0.18.0, revision `d88abc960e188d3cd2498d19117e75d7711d8600`. The Windows binary uses Rust implementations of the protocol. [pyatv v0.18.0 license](https://github.com/postlund/pyatv/blob/v0.18.0/LICENSE.md)

## pyatv MIT notice

Copyright (c) 2020 Pierre Ståhl

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

## SRP test data

The synthetic SRP proof and key values were cross-checked against the Apache-2.0 `@sonn-audio/node-airplay` implementation, revision `a37bd8e45e40e5ab3bbb58b1ec41ac2818ae9e37`, Copyright 2026 Rudy Berends. Its notice attributes independent AirPlay protocol code to Music Assistant contributors, Copyright 2024–2026, under Apache-2.0. The reference implementation is used for verification outside the application. [License](licenses/node-airplay/LICENSE), [Notice](licenses/node-airplay/NOTICE)

## Cargo dependencies

`Cargo.lock` pins the crate versions. [DEPENDENCY-LICENSES.txt](DEPENDENCY-LICENSES.txt) records the Cargo license declarations and packaged license and notice files for the locked `x86_64-pc-windows-msvc` dependency graph, including build dependencies. `build-release.ps1` regenerates the bundle for the portable Windows package. Cargo may report alternative terms for individual crates.
