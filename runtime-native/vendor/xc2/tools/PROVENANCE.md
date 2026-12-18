# Vendored shader tools

These files are the upstream `weile10000/xc2-ns2-recomp` v0.4.0 `tools/shader/` scripts, copied
byte for byte:

| file | upstream path | SHA-256 |
|---|---|---|
| `shader/cache/build_cache.py` | `tools/shader/cache/build_cache.py` | `64314ea7c477eb68b82a69cc9150c548eac85362b13df17c05071086831cd3ce` |
| `shader/cache/ard_index.py` | `tools/shader/cache/ard_index.py` | `33a66114a2557ce8d315dbf72fac550c6f4dae8f4f1d72fdf3d82fc8c50c4c15` |
| `shader/cache/extract_embedded.py` | `tools/shader/cache/extract_embedded.py` | `77b6527e280f2db6e73f4f1a45f05465bdfaf1a8de0206a8f59aa9b04d94418c` |
| `shader/patch_ds_samplers.py` | `tools/shader/patch_ds_samplers.py` | `6728ff1b7d4572252ffb299152dd8bed2ee7d62381f9fc2248a3afb09662d61c` |

The Windows Setup stages them under `<install>/app/tools/` and runs them with the managed Python
payload. `build_cache.py` drives the pinned `spirv_harness.exe`; the launcher supplies the
harness, the archive, the cache and the work paths. The scripts import only the Python standard
library.

They are GPL-3.0-or-later like the rest of the upstream project; `vendor/xc2/LICENSE` is the full
text.
