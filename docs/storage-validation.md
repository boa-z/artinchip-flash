# Native storage inspection and erase dry run

The Tools page provides storage media discovery, partition table text, an experimental geometry probe and an offline erase range calculator. It uses the same selected USB/UART target as the Debug page. Native erase execution has no CLI or GUI entry. The burn page's full-chip erase remains an explicit `upgcmd flasherase` compatibility operation.

| Capability | Status | Evidence and limits |
|---|---|---|
| Media listing (`0x16`) | Native | Luban U-Boot returns a response-declared list of 68-byte type/ID records. A zero-length list is valid. |
| Partition table (`0x17`) | Native, device validation pending | U-Boot accepts a 68-byte media selector and returns up to 128 bytes derived from `GPT`, `MTD` or MTD/UBI environment data. The GUI displays it as text. |
| Geometry (`0x1A`) | Experimental | The host parser expects 24 bytes. The Luban v1.3.2 U-Boot snapshot (`42fe3bc9e2`, inspected at checkout `6812c56d06`) has no `0x1A` registration in `include/artinchip/aicupg.h` or `drivers/aicupg/fwc_cmd.c`. Expect an unsupported probe on builds based on this snapshot. |
| Erase (`0x1B`) | Wire structure only | The local Luban U-Boot snapshot does not register this command. The existing 96-byte host representation is exercised only by a mock. Device-side flags, completion and erase semantics still require evidence. |
| Erase range calculation | Offline | Supports physical partition, region and whole-media arithmetic. It never contacts hardware or produces an executable request. |

## Range inputs

Enter a capacity and erase granularity from a trusted source. For Flash these values are bytes. For MMC, enter both in logical sectors and provide the independently confirmed bytes per sector. The calculator converts to bytes with checked arithmetic. It rejects zero-length, unaligned and out-of-bounds ranges. Offsets and lengths are always byte counts. Partition mode requires the physical partition boundaries. A UBI volume such as `ubiroot:rootfs` is a burn target and its logical bounds cannot be used as a raw NAND erase range. The calculator does not model bad-block remapping, protected areas, or MMC hardware partitions.

## D213 validation

Enter `aicupg usb 0` and confirm stage 1. Run media discovery and record the reported type and ID. Compare partition table text with the deployed image's layout. Where the geometry probe is supported, compare its results against Winbond SPI NAND's 128 MiB capacity, 2 KiB page and 128 KiB erase block. Capture unsupported-command status separately from USB errors. Test offline with those values and confirm range rejection for unaligned or out-of-bounds input. Real erase validation requires independently verified command support, units, flags, bad-block behavior, status and an explicitly authorized sacrificial target.

eFuse read experiments should first identify the board build and its documented read syntax. Luban Linux exposes read-only NVMEM, and some bootloaders expose vendor console commands with different field layouts. The GUI continues to use the Compatibility backend for eFuse commands. An independent SD boot-card writer remains unsupported. Its existing [design note](启动卡设计.md) records layout and target safety requirements.
