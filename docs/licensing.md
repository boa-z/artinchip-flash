# Licensing and provenance

Project-authored source, documentation and checked-in project icons use Apache-2.0. The tracked Git history and file headers, the initial Rust implementation, the project SVG and icon exports, and the checked-in application screenshots were reviewed. The tracked project tree contains Rust implementations of the referenced interfaces and a wrapper that invokes separately installed AiBurn tools. The audit found no bundled vendor executable, firmware image, copied SDK C or Python implementation, or third-party icon set in the tracked project tree. The untracked local macOS diagnostic tree is outside the reviewed distribution. See [LICENSE](../LICENSE) and [NOTICE](../NOTICE).

| Reference | Upstream terms and use |
| --- | --- |
| Luban-Lite `application/baremetal/bootloader/include/aicupg.h`, `lib/aicupg/basic_cmd.c`, `lib/aicupg/fwc_cmd.c`, USB and UART interfaces | Artinchip Technology Co., Ltd. UPG headers and bootloader code are protocol references. The referenced `aicupg.h` identifies Apache-2.0. The Rust library implements the corresponding layouts and command behavior. |
| Luban-Lite `tools/scripts/mk_image.py` | GPL-2.0-or-later upstream. The Rust parser independently reads the documented field widths, file-area sizes and CRC32. The generator is neither shipped nor invoked. |
| AiBurn / `upgcmd` | The optional compatibility backend invokes the user's separately installed copy. Captured protocol fields and CLI option names document interoperability. |

Reference checkout [Luban-Lite at `77fbe30`](https://github.com/artinchip/luban-lite/tree/77fbe30dd2de366fae702ece84e1694153d94591).

The locked Cargo graph uses permissive licenses or approved alternatives for most crates. Select Apache-2.0 for the GPL alternative offered by `self_cell`, MIT for `unescaper`, and MIT or Apache-2.0 for `r-efi`. `serialport` is MPL-2.0 and the attribution file provides its exact versioned crates.io source link. The font assets bundled by `epaint_default_fonts` retain their individual terms, including SIL OFL and Ubuntu Font License, in the generated attributions. The `dispatch 0.2.0` archive and recorded repository revision declare MIT but do not supply a separate license text or copyright line. The report records the upstream declaration alongside the standard MIT text. Any downstream combination with a separately licensed application should be evaluated under that application's own distribution terms.

Native libusb is LGPL-2.1-or-later, independently of the license of the Rust bindings. Windows installers and the ZIP include a replaceable `libusb-1.0.dll` and `libusb-source.zip` with matching upstream source, license and the vcpkg port recipe. Linux and macOS builds use the system or Homebrew shared library and record that dependency. Use `python3 scripts/dependency_licenses.py` to check the locked metadata. Add `--target <rust-triple> --output THIRD-PARTY-LICENSES.txt` to generate the distribution's attributions, including license texts and exact source links.

Portable archives and Windows installers place the license and notice files alongside the programs. The DEB installs them under `/usr/share/doc/artinchip-flash`. The PKG installs them in the GUI bundle's `Contents/Resources` and under `/usr/local/share/doc/artinchip-flash` for CLI users.
