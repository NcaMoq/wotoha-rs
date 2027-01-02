# Third-Party Notices

Wotoha is distributed under the MIT License; see `LICENSE`.

This file describes third-party material intentionally shipped in the Wotoha
container image. It is an attribution and distribution record, not legal
advice or a substitute for a downstream distributor's license review.

## OCI image distribution

The supported production artifact is the lower-case GHCR image
`ghcr.io/ncamoq/wotoha-rs`, built for `linux/amd64`. The final image contains
the Wotoha executable, embedded Beat This!/RTen model assets, and pinned
yt-dlp and Deno runtime executables. It also contains a version- and
wheel-hash-pinned Python environment for the opt-in yt-dlp API worker, plus
the updater script and public signing key. The worker is not selected by
default; CLI extraction remains the default. The image keeps this notice and
the project license under `/app/licenses/`; `/wotoha` is the persistent
application area.

The bundled yt-dlp executable is distributed under the GNU General Public
License version 3 or later by the upstream
[yt-dlp project](https://github.com/yt-dlp/yt-dlp), from the pinned
`yt-dlp/yt-dlp-nightly-builds` release recorded in
`deploy/third-party-versions.env`. Corresponding source and license terms are
available from that official repository. Deno is distributed under the MIT
License by [Deno Land](https://github.com/denoland/deno), from the pinned
release recorded in the same file. These upstream programs remain separate
from Wotoha's MIT-licensed code and are not linked into the Rust executable.

The optional Python worker uses the yt-dlp Python distribution and Requests,
plus their pinned runtime dependencies. Exact package versions, wheel SHA-256
hashes, package metadata, and the corresponding license texts are included
under `/app/licenses/python-worker/` in the OCI image. The pinned yt-dlp
Python wheel declares Unlicense; Requests declares Apache-2.0, certifi
MPL-2.0, charset-normalizer MIT, idna BSD-3-Clause, and urllib3 MIT. These
packages are separate runtime dependencies and are loaded only when an
administrator explicitly selects the Python worker backend.

Bandcamp extraction always uses the bundled yt-dlp CLI, including when the
Python worker backend is selected for other sites. Bandcamp requires browser
impersonation; the image's CLI bundle includes curl_cffi while the Python
worker environment does not add a curl_cffi dependency.

The Compose updater downloads both official release artifacts, `yt-dlp_linux`
and the `yt-dlp` Python zipapp, from the configured stable or nightly yt-dlp
repository. It verifies the upstream detached signature on SHA2-256SUMS with
the primary key fingerprint recorded in `deploy/yt-dlp-public.key`, then
checks both artifact hashes before installation. The files remain separate
upstream programs under yt-dlp's applicable licenses; the updater does not
modify their contents. The image includes curl, GnuPG, and jq for this
verified update path.

## Rust application dependencies

The gateway library is vendored at the locked upstream package version shown
in `vendor/serenity/Cargo.toml` because the workspace applies a local Cargo
patch and must build deterministically without resolving that package from a
moving registry checkout. The vendored tree is reviewed as source, its
`LICENSE.md` is retained, and updates must record the upstream release version,
the complete local diff, and the reason each local patch is still needed.
To update it, compare the new upstream release against the current vendored
tree, rerun the full workspace and container gates, and remove the local patch
when the upstream release makes it unnecessary.

The OCI image includes:

- `/app/licenses/Cargo.lock`.
- `/app/licenses/rust/license-inventory.json`, generated from locked Cargo
  metadata.
- `/app/licenses/rust/THIRD_PARTY_LICENSES.html`, generated with cargo-about
  0.9.1 from the locked dependency graph. It provides dependency attribution,
  full license texts, `used_by` information, and versioned crates.io links.
- `/app/licenses/rust/THIRD_PARTY_ATTRIBUTIONS.txt`, generated from standalone
  `COPYRIGHT` and `NOTICE` files shipped by the locked Rust dependencies.

The image build rejects a workspace package whose Cargo metadata declares
neither a license expression nor a license file. The JSON inventory is
machine-readable license traceability; the accompanying HTML and attribution
text are the human-readable license and notice bundle. They are not a
standards-certified SBOM, a source bundle, or a license-compatibility
determination. Downstream image redistributors must review the material and
satisfy the applicable notice and source-availability terms for their
distribution.

### Beat This! embedded model assets

The neural beat detector embeds two ONNX assets from the pinned
[beat-this-rs commit `089b509247e6fdcec666511c0dcf0d5f39c21e73`](https://github.com/danigb/beat-this-rs/tree/089b509247e6fdcec666511c0dcf0d5f39c21e73)
using `include_bytes!`; the OCI image therefore contains the models in the
executable and does not duplicate the approximately 10 MiB `.onnx` file. The
copyright attribution and complete pinned MIT license texts are included in
the image's `/app/licenses/models/` directory. No training files or datasets are included.
CPJKU's primary README says that the code and
published model weights are MIT-licensed while noting that some training files
may have separate terms; downstream distributors should review the terms that
apply to their distribution.

| Embedded asset | SHA-256 | Size | Upstream Git blob |
| --- | --- | ---: | --- |
| `beat_this_small.onnx` | `a5f8d39d989f31859454ba27afe61c5317ca95e4d9373e6853e5361b8937172f` | 10,555,592 | `4f43223f38751cdb40ed1d7cff44acccaf7e3794` |
| `mel_spectrogram.onnx` | `fdd59e65c515331308e4c8841edf99972deca646bdf6197744c2a5b7755e3de9` | 270,742 | `d54915ce662785df07343af176cb61be61283448` |

The files originate at the pinned commit's
[`models/` paths](https://github.com/danigb/beat-this-rs/tree/089b509247e6fdcec666511c0dcf0d5f39c21e73/models).
The pinned conversion script documents that they are exports of official
Beat This! checkpoints from the JKU cloud:
[`scripts/ckpt2onnx.py`](https://github.com/danigb/beat-this-rs/blob/089b509247e6fdcec666511c0dcf0d5f39c21e73/scripts/ckpt2onnx.py).
The original project's primary
[license section at the model-source commit `b95c8ab0c58c2d9fcfd40508ae8dffbc05ac4f5c`](https://github.com/CPJKU/beat_this/blob/b95c8ab0c58c2d9fcfd40508ae8dffbc05ac4f5c/README.md#license)
states that its code and published model weights are MIT-licensed and carries
`Copyright (c) 2024 Institute of Computational Perception, JKU Linz, Austria`.
The original MIT text is retained from the corresponding
[LICENSE commit `72f586c02402bce53cb9bf30029bd4c2f620efa0`](https://github.com/CPJKU/beat_this/blob/72f586c02402bce53cb9bf30029bd4c2f620efa0/LICENSE).
The corresponding reference paper is
["Beat This! Accurate Beat Tracking Without DBN Postprocessing"](https://arxiv.org/abs/2407.21658)
(ISMIR 2024).
The pinned port's
[LICENSE](https://github.com/danigb/beat-this-rs/blob/089b509247e6fdcec666511c0dcf0d5f39c21e73/LICENSE)
retains that notice and adds `Copyright (c) 2025 danigb (Rust port)`. The
image's model bundle includes complete copies of both texts, not links only.

The embedded runtime uses RTen `0.24.0`. RTen and its `rten-tensor`
subcrate declare `MIT OR Apache-2.0` in the pinned upstream
[workspace manifest](https://github.com/robertknight/rten/blob/v0.24.0/Cargo.toml)
and [tensor manifest](https://github.com/robertknight/rten/blob/v0.24.0/rten-tensor/Cargo.toml).
All RTen `0.24.0` crates in the locked graph are covered by the generated
Rust license bundle above; no additional model-specific license is inferred
from RTen's runtime license.

### MPL-2.0 source availability

The locked release dependency graph includes the Mozilla Public License 2.0
(MPL-2.0) components below. When a distributed Wotoha image includes
Covered Software from one of these crates, corresponding source for the exact
listed version is available from its versioned crates.io download link. These
links provide the source-location notice for Executable Form distribution under
MPL-2.0 section 3.2. Wotoha does not modify the listed third-party crates.

| Component | Version | Corresponding Source |
| --- | ---: | --- |
| [hpke-rs](https://crates.io/crates/hpke-rs/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/hpke-rs/0.6.1/download) |
| [hpke-rs-crypto](https://crates.io/crates/hpke-rs-crypto/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/hpke-rs-crypto/0.6.1/download) |
| [hpke-rs-libcrux](https://crates.io/crates/hpke-rs-libcrux/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/hpke-rs-libcrux/0.6.1/download) |
| [hpke-rs-rust-crypto](https://crates.io/crates/hpke-rs-rust-crypto/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/hpke-rs-rust-crypto/0.6.1/download) |
| [symphonia](https://crates.io/crates/symphonia/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia/0.5.5/download) |
| [symphonia](https://crates.io/crates/symphonia/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia/0.6.1/download) |
| [symphonia-bundle-flac](https://crates.io/crates/symphonia-bundle-flac/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-bundle-flac/0.5.5/download) |
| [symphonia-bundle-flac](https://crates.io/crates/symphonia-bundle-flac/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-bundle-flac/0.6.1/download) |
| [symphonia-bundle-mp3](https://crates.io/crates/symphonia-bundle-mp3/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-bundle-mp3/0.5.5/download) |
| [symphonia-bundle-mp3](https://crates.io/crates/symphonia-bundle-mp3/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-bundle-mp3/0.6.1/download) |
| [symphonia-codec-aac](https://crates.io/crates/symphonia-codec-aac/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-codec-aac/0.5.5/download) |
| [symphonia-codec-aac](https://crates.io/crates/symphonia-codec-aac/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-codec-aac/0.6.1/download) |
| [symphonia-codec-adpcm](https://crates.io/crates/symphonia-codec-adpcm/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-codec-adpcm/0.5.5/download) |
| [symphonia-codec-adpcm](https://crates.io/crates/symphonia-codec-adpcm/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-codec-adpcm/0.6.1/download) |
| [symphonia-codec-alac](https://crates.io/crates/symphonia-codec-alac/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-codec-alac/0.5.5/download) |
| [symphonia-codec-alac](https://crates.io/crates/symphonia-codec-alac/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-codec-alac/0.6.1/download) |
| [symphonia-codec-pcm](https://crates.io/crates/symphonia-codec-pcm/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-codec-pcm/0.5.5/download) |
| [symphonia-codec-pcm](https://crates.io/crates/symphonia-codec-pcm/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-codec-pcm/0.6.1/download) |
| [symphonia-codec-vorbis](https://crates.io/crates/symphonia-codec-vorbis/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-codec-vorbis/0.5.5/download) |
| [symphonia-codec-vorbis](https://crates.io/crates/symphonia-codec-vorbis/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-codec-vorbis/0.6.1/download) |
| [symphonia-common](https://crates.io/crates/symphonia-common/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-common/0.6.1/download) |
| [symphonia-core](https://crates.io/crates/symphonia-core/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-core/0.5.5/download) |
| [symphonia-core](https://crates.io/crates/symphonia-core/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-core/0.6.1/download) |
| [symphonia-format-caf](https://crates.io/crates/symphonia-format-caf/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-format-caf/0.6.1/download) |
| [symphonia-format-isomp4](https://crates.io/crates/symphonia-format-isomp4/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-format-isomp4/0.5.5/download) |
| [symphonia-format-isomp4](https://crates.io/crates/symphonia-format-isomp4/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-format-isomp4/0.6.1/download) |
| [symphonia-format-mkv](https://crates.io/crates/symphonia-format-mkv/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-format-mkv/0.5.5/download) |
| [symphonia-format-mkv](https://crates.io/crates/symphonia-format-mkv/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-format-mkv/0.6.1/download) |
| [symphonia-format-ogg](https://crates.io/crates/symphonia-format-ogg/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-format-ogg/0.5.5/download) |
| [symphonia-format-ogg](https://crates.io/crates/symphonia-format-ogg/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-format-ogg/0.6.1/download) |
| [symphonia-format-riff](https://crates.io/crates/symphonia-format-riff/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-format-riff/0.5.5/download) |
| [symphonia-format-riff](https://crates.io/crates/symphonia-format-riff/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-format-riff/0.6.1/download) |
| [symphonia-metadata](https://crates.io/crates/symphonia-metadata/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-metadata/0.5.5/download) |
| [symphonia-metadata](https://crates.io/crates/symphonia-metadata/0.6.1) | `0.6.1` | [download](https://crates.io/api/v1/crates/symphonia-metadata/0.6.1/download) |
| [symphonia-utils-xiph](https://crates.io/crates/symphonia-utils-xiph/0.5.5) | `0.5.5` | [download](https://crates.io/api/v1/crates/symphonia-utils-xiph/0.5.5/download) |

Upstream project repositories are [hpke-rs](https://github.com/cryspen/hpke-rs)
and [Symphonia](https://github.com/pdeljanov/Symphonia). The
[MPL-2.0 terms](https://www.mozilla.org/MPL/2.0/) govern these components;
Mozilla's [MPL FAQ](https://www.mozilla.org/en-US/MPL/2.0/FAQ/) provides
additional context about distributing Executable Form.
