# Media Router integration

This isolated AGPL-3.0-or-later component contains the Media Router JPEG and animation implementations and their tests, copied from Media Router commit 9a0732e0120e149e67fb24edce06bb88635608ef. The original project copyright and license are retained in LICENSE.

Build with `cargo build --locked --release --manifest-path integrations/media-router/Cargo.toml -p pemia-media-router`. The executable is an internal, version-coupled host interface, not a general user CLI. Invoke it as `pemia-media-router OPERATION INPUT [OUTPUT]`; success returns JSON on stdout and exit code 0, and failure returns a nonzero exit status. Operations: `jpeg-convert`, `jpeg-verify`, `jpeg-restore`, `inspect-ugoira`, `has-ugoira`, `gif`, `exact-gif`, `apng`, `pack-ugoira`, `restore-ugoira`. It never deletes the input. Outputs use the existing no-clobber and validation contracts.

Use `jpeg-optimize` or `animation-optimize` for realtime optimization. Both require strictly fewer bytes, keep the original, and return an `outcome` of `optimized` or `source_retained`. Animation optimization requires exact timing, alpha, and decoded samples within its search budget. A nonzero exit indicates decoding, verification, or an unavailable candidate. Explicit conversion and restoration operations retain their export contracts.
