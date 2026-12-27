<p align="center">
  <h1 align="center">haki-dl</h1>
  <p align="center">
    Async Rust library and CLI for downloading and recording HLS, DASH, and Smooth Streaming (MSS) streams.
  </p>
  <p align="center">
    <a href="https://crates.io/crates/haki-dl"><img src="https://img.shields.io/crates/v/haki-dl.svg" alt="Crates.io"></a>
    &nbsp;&nbsp;
    <a href="https://docs.rs/haki-dl"><img src="https://img.shields.io/docsrs/haki-dl" alt="docs.rs"></a>
    &nbsp;&nbsp;
    <a href="LICENSE-MIT"><img src="https://img.shields.io/crates/l/haki-dl.svg" alt="License"></a>
    &nbsp;&nbsp;
    <img src="https://img.shields.io/badge/MSRV-1.88-blue.svg" alt="MSRV 1.88">
  </p>
</p>

---

[Rust API](https://docs.rs/haki-dl/latest/haki_dl/) · [CLI reference](https://docs.rs/haki-dl/latest/haki_dl/cli/) · [Examples](./examples)

## Installation

### Rust library

Use `haki_dl` in your Rust code and run download sessions on a Tokio runtime.

| Library support | Command |
| --- | --- |
| Default features (`cli` and `mp4forge`) | `cargo add haki-dl` |
| Core library without optional features | `cargo add haki-dl --no-default-features` |
| In-process MP4 support without the CLI feature | `cargo add haki-dl --no-default-features --features mp4forge` |
| JSON-RPC over HTTP and WebSocket | `cargo add haki-dl --features rpc` |
| Serde support for metadata and reports | `cargo add haki-dl --features serde` |

Combine features with commas, as in `cargo add haki-dl --features rpc,serde`.

### CLI

| Installation | Command |
| --- | --- |
| Default CLI | `cargo install haki-dl --locked` |
| Include the JSON-RPC server | `cargo install haki-dl --locked --features rpc` |
| From a local checkout | `cargo install --path .` |

Download sessions require FFmpeg. Put `ffmpeg` on your `PATH` or pass its location with `--ffmpeg-binary-path`.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in haki-dl by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
