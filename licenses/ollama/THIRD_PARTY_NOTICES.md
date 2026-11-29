# Third-party notices: the bundled Ollama

Quiet Rabbit ships Ollama 0.40.19, taken from the upstream release archive for
each platform and checked against its published SHA-256 (see
`scripts/ollama/pin.json` in the Quiet Rabbit source). The program is renamed to
`qr-ollama`; no file is otherwise modified. CUDA and ROCm libraries, the macOS
MLX libraries and, on Linux, `libgomp` are left out. On platforms where a copy
of a library arrives as a symbolic link, the bundle may hold it as a second copy
of the same file.

## Texts that come with the upstream archive (in `lib/ollama/`)

| File | Covers |
|---|---|
| `GO_LICENSE` | Ollama itself (MIT, the `github.com/ollama/ollama/LICENSE` section) and the Go modules built into it |
| `LLAMA_CPP_LICENSE` | llama.cpp and ggml: `llama-server`, the `libllama*`, `libmtmd` and `libggml*` libraries, including the Vulkan backend |
| `LLAMA_CPP_VENDORS_LICENSE` | code vendored into llama.cpp |
| `CPP_HTTPLIB_LICENSE` | cpp-httplib |
| `DLPACK_LICENSE`, `FMT_LICENSE`, `PICOJSON_LICENSE`, `XGRAMMAR_LICENSE`, `XGRAMMAR_NOTICE`, `MLX_LICENSE`, `MLX_C_LICENSE` | components upstream lists with its builds (the MLX libraries themselves are left out) |

## Libraries the upstream archive ships without a text (Windows only)

The texts are in `licenses/` beside this file.

| Files in `lib/ollama/` | Project | License text | Text taken from |
|---|---|---|---|
| `libc++.dll` | LLVM libc++ | `LLVM-libcxx-LICENSE.txt` (Apache-2.0 with LLVM exceptions) | github.com/llvm/llvm-project, tag `llvmorg-23.1.6`, `libcxx/LICENSE.TXT` |
| `libunwind.dll` | LLVM libunwind | `LLVM-libunwind-LICENSE.txt` (same) | same tag, `libunwind/LICENSE.TXT` |
| `libomp.dll` | LLVM OpenMP runtime | `LLVM-openmp-LICENSE.txt` (same) | same tag, `openmp/LICENSE.TXT` |
| `libwinpthread-1.dll` | mingw-w64 winpthreads | `mingw-w64-winpthreads-COPYING.txt` | sourceforge.net/p/mingw-w64/mingw-w64, tag `v14.0.0`, `mingw-w64-libraries/winpthreads/COPYING` |

The upstream archive does not say which version of these libraries it was built
with, so each text is the current one from the project, not one matched to the
binary.

## Microsoft Visual C++ runtime (Windows only)

`lib/ollama/vulkan/` holds these Microsoft files, as upstream ships them:

- `concrt140.dll`
- `msvcp140.dll`, `msvcp140_1.dll`, `msvcp140_2.dll`
- `msvcp140_atomic_wait.dll`, `msvcp140_codecvt_ids.dll`
- `vccorlib140.dll`
- `vcruntime140.dll`, `vcruntime140_1.dll`, `vcruntime140_threads.dll`

They are Microsoft software, not open source, and the upstream archive carries
no license text for them. Their redistribution terms have not yet been checked
for Quiet Rabbit. That check has to happen before a Windows release.
