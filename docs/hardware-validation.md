# D213 hardware validation

Status pending maintainer execution. Record each case independently. Use a recoverable D213 test board and board-specific firmware. Preserve the original bootable image and configuration, verify the recovery procedure, and use a stable power supply and a known data cable. Record OS, host build SHA (`artinchip-flash --version`), board revision, bootloader build, storage type/ID and image SHA-256 before connecting.

1. **Discover and pin USB.** Put the board in upgrade mode as documented for its bootloader. Save `artinchip-flash --json scan` and `artinchip-flash --verbose scan` output. Record the bus and port path. Confirm that two attached ArtInChip boards require an explicit selection and that the selected physical port remains the same when the address changes after re-enumeration.
2. **Check the image offline.** Run `artinchip-flash info IMAGE` and `artinchip-flash burn IMAGE --plan --json > plan.json`. Verify product, version, media and ID, the intended target list, CRCs, and that expected DDR/SPL/bootloader updater items are selected for a ROM-stage image. Verify a damaged copy is rejected during planning.
3. **Burn a single partition.** Use a recoverable image and a non-boot-critical partition supported by the board. In stage 1 inspect `artinchip-flash burn IMAGE --partition PARTITION --no-updater --plan --json`. Confirm `mode` is 1 and the component selection is `image.info` plus the requested target. Run the matching burn with `--device PORT-PATH --log-file partition.log` and confirm the selected partition changed as intended while the other target partitions retain their known contents.
4. **Run a complete USB upgrade.** Starting in stage 0, verify the correct USB port, then run `artinchip-flash --verbose burn IMAGE --device PORT-PATH --log-file full-usb.log`. Record RAM updater transfer, the reconnect at the same port, bootloader `HWINFO`, negotiated block size, selected components and CRC/result responses where supported. Confirm end-upgrade, reboot and the new application version after startup.
5. **Verify UART.** Capture a serial console log and release the monitor before the burn. Use `artinchip-flash serial-list`, a specific `--uart PORT`, and the board's documented boot console baud. Test handshaking and the same stage-specific plans using `--log-file uart.log`. Record framing/retry behavior, negotiated `--speed` if used, updater handoff and the reboot. Confirm the selected UART does not change when another adapter is connected.
6. **Verify the GUI.** Load the same image, compare the displayed metadata and plan to the CLI, select the pinned device and confirm the boot stage. Run equivalent partition and complete tests. Save the JSON progress log and confirm status, completion, errors and cancellation appear as expected. Start with no device attached to verify the empty-device hint and disabled or rejected burn action.
7. **Check cancellation and recovery.** On the recoverable board, request cancellation during a transfer and record the last completed chunk, terminal event and boot stage. In a separate run disconnect the data cable during a selected transfer. Verify a required transfer failure stops the job, reselect the pinned device after reconnection, and recover with the board's documented procedure. Re-run a known-good plan and verify boot. Test timeout and reconnect duration without using an irreplaceable image or board.
8. **Check optional pre-erase only if separately scheduled.** Use a disposable board and verify the exact media type/ID and port binding. Record vendor tool version and both pre- and post-erase stage probes. Partition plans and unpinned targets should be rejected. Keep vendor and native log output to establish which tool performed each step.

For a verbose CLI transcript with machine-readable progress, use `artinchip-flash --verbose burn IMAGE --device PORT-PATH --json --log-file events.jsonl > stdout.jsonl 2> stderr.log` after verifying the plan and board. Save the shell exit status, CLI plan, GUI logs and any serial console output with the table.

| Case | Host / build | Board / bootloader / firmware hash | Transport / pinned target | Expected | Observed / exit status | Logs | Status |
| --- | --- | --- | --- | --- | --- | --- | --- |
| USB discovery and ambiguity | | | | | | | Pending |
| Image and plan | | | | | | | Pending |
| Partition burn and CRC | | | | | | | Pending |
| USB full burn, reconnect and reboot | | | | | | | Pending |
| UART stage changes and framing | | | | | | | Pending |
| GUI progress and empty-device state | | | | | | | Pending |
| Cancellation, disconnect and recovery | | | | | | | Pending |
| Optional vendor pre-erase | | | | | | | Pending |
