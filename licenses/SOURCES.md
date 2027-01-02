# Where the licence texts in licenses/ come from

items.id=600. Each file is the upstream text, unchanged, taken on 2026-12-13.
When a pin in the "Pin" column moves, take the text again from the new version
and update its row. `scripts/release/generate_notices.py` reads the versions
from the pins themselves, but not these texts.

| File | Source | Pin | SHA-256 |
|---|---|---|---|
| `sqlcipher/LICENSE.md` | `LICENSE.md` in github.com/sqlcipher/sqlcipher | commit 367f8d6 (tag v4.21.0; `SQLCIPHER_COMMIT` in `scripts/release/build_sqlcipher.sh`) | `2a2826f6acf46fa650730cf42cbb22a642be33a7ef119c9c4f4bf6daf3bef48e` |
| `openssl/LICENSE.txt` | `LICENSE.txt` in `openssl-3.5.10.tar.gz` from the openssl/openssl GitHub release, after checking the archive against `OPENSSL_SHA256` | `OPENSSL_VERSION` in `scripts/release/build_sqlcipher.sh`. The archive has no NOTICE file. | `7d5450cb2d142651b8afa315b5f238efc805dad827d91ba367d8516bc9d49e7a` |
| `ggml/LICENSE` | `LICENSE` in github.com/ggml-org/ggml | commit 3af5f57 (`ggml.commit` in `scripts/privacy_filter/pins.json`) | `94f29bbed6a22c35b992c5c6ebf0e7c92f13b836b90f36f461c9cf2f0f1d010d` |
| `cef/LICENSE.txt` | `LICENSE.txt` at the top of the pinned CEF archive (`scripts/cef/cef-archive-pin.txt` once items.id=1037 lands), after checking its SHA-256 | CEF 158.0.7, Chromium 158.0.8127.108 | `058c3827ffb827ff3edda471ae7e1bb1d1aa5931985f0126043ccd33409e792f` |
| `spdx/<id>.txt` | `text/<id>.txt` in github.com/spdx/license-list-data | tag v3.29.0 | see below |

The SPDX texts are the standard texts, printed for the crates that ship no
licence file of their own (46 of the 626 crates across the three targets):

| File | SHA-256 |
|---|---|
| `spdx/Apache-2.0.txt` | `074e6e32c86a4c0ef8b3ed25b721ca23aca83df277cd88106ef7177c354615ff` |
| `spdx/BSD-3-Clause.txt` | `5a93d5831e1297ab10fe643e1a631e83be392896da14ee2951285a79012df69d` |
| `spdx/BSL-1.0.txt` | `84c6ef3ea9e3254a54d0acf5d3e0c61ae011b8fef7dd6940591cf060e6380a8f` |
| `spdx/CC0-1.0.txt` | `a2010f343487d3f7618affe54f789f5487602331c0a8d03f49e9a7c547cf0499` |
| `spdx/MIT.txt` | `b05785f9f18e6716bab63424b11454513b9943a222595b70411009202fc592b5` |
| `spdx/MPL-2.0.txt` | `66a3107d5ad6a058aab753eaac2047ccb2ed0e39465dd0fe5844da3e300d5172` |
| `spdx/Zlib.txt` | `bfb1112d49db5b1daecdfef24bd7e2f3ea0bafb33aa67aa0ab51e2bf8407c03d` |

`spdx/BSL-1.0.txt` is the Boost Software License, not the Business Source
License that Quiet Rabbit itself uses.

The texts already in the repository before items.id=600 keep their own
records: `licenses/ollama/` (items.id=984), `licenses/privacy-filter/`
(items.id=678), `scripts/privacy_filter/LICENSE.privacy-filter.cpp` and
`frontend/src/assets/fonts/` (items.id=582).

## Models Quiet Rabbit can download (not in any package)

These entries in `notices.json` carry no licence file of their own except the
standard Apache-2.0 text. Each licence was read at its source on the date
given; re-read it when the pinned digest in
`src-tauri/src/providers/curated_models.rs` changes.

| Model (tag) | Licence | Read at | Date read |
|---|---|---|---|
| EmbeddingGemma (`embeddinggemma:latest`) | Gemma Terms of Use, "Last modified: March 24, 2025" | the licence layer of `library/embeddinggemma:latest` on ollama.com (blob `1adbfec9dcf0`) | copy of 2026-10-23, read 2026-12-26 |
| PaddleOCR-VL 1.6 (`seriouswebby/paddleocr-vl-1.6:latest`) | Apache-2.0 | the model card of `PaddlePaddle/PaddleOCR-VL-1.6` on Hugging Face (copy of 2026-12-20) and the `seriouswebby/paddleocr-vl-1.6` page on ollama.com (copy of 2026-11-28), both read 2026-12-26 | 2026-12-26 |

The PaddleOCR-VL copy is packaged by an independent Ollama publisher; its own
licence layer was not read, and the page says the package is not affiliated
with PaddlePaddle. The Llama and Qwen rows are recorded on items.id=600.
