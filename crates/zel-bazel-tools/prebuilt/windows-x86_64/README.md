# Windows launcher prebuilts

These are the x86-64 Windows launchers from the official Bazel 9.3.2 release,
distributed under the Apache License 2.0 (see the repository's `LICENSE`).
They dynamically require the Microsoft Visual C++ runtime, as in Bazel's
distribution. Source: `src/tools/launcher` and its dependencies in
https://github.com/bazelbuild/bazel/tree/9.3.2.

Extracted from `embedded_tools/tools/launcher/` in
https://github.com/bazelbuild/bazel/releases/download/9.3.2/bazel_nojdk-9.3.2-windows-x86_64.exe,
whose SHA-256 is `b3084be02062def7f967f094b57113c246fa2c4bad31f8814ef886fe9ca64386`.

| File | SHA-256 |
| --- | --- |
| launcher.exe | `407db8fc1fd7feb7f66fb3f05415d265dc6187422ccbb5dea301661149cff329` |
| launcher_maker.exe | `4b4feaa0d320c620ff76a272c0728fe3d7b16db4634dd56a98a570589956fb67` |
| def_parser.exe | `19f1ae655b6b3be3583f05344c7bf4e72a717494a68253caaae6462ed0f8cb1c` |

`def_parser.exe` (from `embedded_tools/tools/def_parser/` in the same release) generates the `.def` export list that the `windows_export_all_symbols` feature needs when `cc_library`/`cc_binary` build DLLs. `@bazel_tools//tools/def_parser:def_parser` selects it on a Windows host.

## Windows test wrapper and XML writer

`tw.exe` (`//tools/test:test_wrapper`) and `xml.exe` (`//tools/test:xml_writer`) are taken from
`embedded_tools/tools/test/` of the same release archive. Bazel runs tests on Windows through
`tw.exe` instead of `test-setup.sh`, and `xml.exe` writes `test.xml` instead of `generate-xml.sh`.

| File | SHA-256 |
| --- | --- |
| tw.exe | `1cdfec82c560aebaba119e3e9b1b9418c6469a60b7e389eee051bc67b563573b` |
| xml.exe | `cba434f827d120fdff965ce37ef791300e53e3d9720bad690d696c5988e255c2` |
