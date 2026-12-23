# Windows ARM64 launcher prebuilts

These native ARM64 launchers are from the official Bazel 9.3.2 release, under
Apache License 2.0 (see `LICENSE` and the `src/tools/launcher` source headers).
They require the Microsoft Visual C++ ARM64 runtime, like Bazel itself.

Extracted from `embedded_tools/tools/launcher/` in
https://github.com/bazelbuild/bazel/releases/download/9.3.2/bazel_nojdk-9.3.2-windows-arm64.exe.
The release and its published checksum were verified before extraction:
`165e2a45601fbc3d59f9fb4dea6769fe646d17118d3835f6db1a0e4d8b6e9eb1`.

| File | SHA-256 |
| --- | --- |
| launcher.exe | `b595b725b2a03ac8e62d594bd4760de0fd518e59eb84a7aca0d22d771b41f341` |
| launcher_maker.exe | `2bc16706893c8c62fb6b6b9b2bfe5edd6623b57c1f5f185d7ef761779c3df1f8` |

Cargo and Bazel embed both architectures, and select the default launcher using
the Zel binary's target architecture, not the machine doing the compilation.
No VC runtime DLLs are redistributed by Zel. Install the corresponding
[Microsoft Visual C++ Redistributable](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist)
on the execution machine.
| def_parser.exe | `9ba59cfec4ea740b8444f0a7b017702dde2f9518f23c9a06e69a11bf903f817e` |

`def_parser.exe` (from `embedded_tools/tools/def_parser/` in the same release) generates the `.def` export list that the `windows_export_all_symbols` feature needs when `cc_library`/`cc_binary` build DLLs. `@bazel_tools//tools/def_parser:def_parser` selects it on a Windows host.

## Windows test wrapper and XML writer

`tw.exe` (`//tools/test:test_wrapper`) and `xml.exe` (`//tools/test:xml_writer`) are taken from
`embedded_tools/tools/test/` of the same release archive. Bazel runs tests on Windows through
`tw.exe` instead of `test-setup.sh`, and `xml.exe` writes `test.xml` instead of `generate-xml.sh`.

| File | SHA-256 |
| --- | --- |
| tw.exe | `d1b5367220f6835f3f10ad1bf66b3088f1c500ac8f679cfa113e167293b10111` |
| xml.exe | `f24456e5746e0ffb6035624dd0d9e2847faaae4baedc6b5051fbdf4a2e703d32` |
