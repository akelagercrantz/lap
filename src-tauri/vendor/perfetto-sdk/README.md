# Perfetto SDK patch

`perfetto-sdk-sys` 1.3.0 passes the Clang-only warning flags
`-Wno-redundant-move` and `-Wno-unused-const-variable` directly to every C++
compiler. MSVC interprets these as invalid `/Wno-*` options and aborts.

The local crate changes those two calls from `flag` to `flag_if_supported` and
adds the `/bigobj`, `WIN32_LEAN_AND_MEAN`, and `NOMINMAX` settings recommended
by Perfetto for MSVC builds.
The remaining directories are the exact dependencies emitted by `cargo vendor`
for the isolated Perfetto SDK dependency graph; Cargo currently patches only
`perfetto-sdk-sys-1.3.0`.
