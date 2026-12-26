# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog] and this project adheres to [Semantic Versioning].

## [Unreleased]

### Added

- `SdCard::get_card_identification` (CMD10), with CRC7-validated CID and
  manufacturing-date parsing, synchronized from upstream develop.
- `move_file_in_dir` and `link_file_in_dir` on `VolumeManager` and `Directory`:
  the short-name counterparts of the long-name move and link. They file the
  exact 8.3 name asked for as a plain entry, where the long-name variants
  derive a `NAME~1.EXT` alias for whatever they are given, so a caller that
  finds its files by short name keeps finding them after a move. Same two
  writes, same window between them, same recovery by unlinking.
- `move_files_in_dir` on `VolumeManager` and `Directory`: the short-name move
  for up to `MAX_MOVE_BATCH` (16) names, each keeping its name, in four
  directory walks and one write per block touched, where a run of single
  moves walks six times per name. Every link lands before any unlink, so a
  cut batch leaves each file under its old name, its new one, or both, and
  is recovered as a cut single move is. Each name's `MoveFate` reports a
  missing source or a taken destination name instead of an error.
- `read_blocks` on `VolumeManager` and `File`: reads whole blocks of a file
  straight into the caller's buffer, asking the device for each run that
  lies together on the disk (the rest of a cluster, at most) in one call.
  `read` fetches through the single-block cache one block per device call
  whatever its buffer size, which on an SPI card is a command and a token
  wait per block. The position must be on a block boundary.

### Changed

- `BlockCache` keeps one FAT sector beside its data sector, so following a
  file's cluster chain and reading the file no longer evict each other, and
  `read_blocks` leaves both cached. A `VolumeManager` is 520 bytes larger.
  FAT sectors now go through `BlockCache::read_fat`, `read_fat_mut` and
  `write_back_fat`, which replaces `write_back_with_duplicate`.
- A `VolumeManager` remembers up to 16 places along the cluster chain of the
  open file followed furthest. A seek behind the current cluster starts from
  the nearest one instead of the start of the file. This takes 80 bytes.

### Fixed

- The search for a free cluster remembers the two longest runs it found in use
  and passes over them. Replacing a file frees clusters below the search hint, so
  rewriting a set of small files read the FAT of every large file after them
  once per file. The FAT of an open volume must not be changed through
  `VolumeManager::device`.
- Synchronize with upstream's FAT16/FAT32 allocation bounds, ordinary
  delete-and-reclaim, truncated-chain validation and long-name lookup fixes;
  retain the fork's additional crash-recovery and LFN integrity guards.
- `truncate_cluster_chain` did not count the last cluster it freed, so every
  truncation left the free-cluster count one short, and allocation then
  decremented a count of zero while the FAT scan still found space: a panic
  with overflow checks, a wrap to `u32::MAX` without. Every freed cluster now
  counts, and allocation stops the count at zero.
- A multi-block read on SPI that failed part way returned before sending
  `CMD12`, leaving the card streaming blocks into whatever command came next.
  The stop is now sent once the `CMD18` write has been attempted, since
  neither a write that reports an error (the transaction can fail after its
  bytes went out) nor a lost response says whether the card took it; the
  first error is still the one returned. A card too busy to be sent `CMD18`
  gets no `CMD12`.
- A multi-block write on SPI that failed part way returned before the stop
  token, leaving the card taking blocks. The token now follows once the
  `CMD25` write has been attempted, and the first error is returned.
- A move whose source unlink reported an error unlinked the destination to
  undo itself, but an error from a write does not mean it did not land: an
  SD card can take the sector and fail the status read after it. If the
  unlink had landed, the undo took the file's last name and stranded its
  chain. Both moves now look for the source again first: still there, the
  destination is undone as before; gone, the move completed and returns
  `Ok`; unanswerable, the destination stays and the error is returned.
- Making a directory freed its cluster on any error publishing the name, and
  the long-name writer retired its long-name slots on any error writing the
  short entry. Both assumed the failed write had not landed. If it had, the
  first left a live directory naming a free cluster, handed to the next
  allocation, and the second left the file answering only to its alias.
  make_dir now asks the parent before freeing: named, the directory is made
  and returns `Ok`; not named, the cluster is freed; unanswerable, it leaks.
  The long-name writer reads the short entry back before cleaning up, and
  retires a long-name slot whose own write failed along with the rest.

## [Version 0.10.0] - 2026-07-24

### Changed

- Moved a lot of fundamental SD card traits and types into a separate `embedded-sdmmc-types` crate.
  The library and its `blockdevice` module which mostly retain the same structure are re-exported.
- Updated to `defmt` 1.0.1, `embedded-hal-bus` 0.3.0, `env_logger` 0.11.8, `heapless` 0.9.1, and `hex-literal` 1.0.0.
- Raised the minimum supported Rust version to 1.87.0.
- Removed `core-error` feature as MSRV is now above 1.81
- Set edition to 2024
- Removed `Error::DeleteDirAsFile` (breaking change)
- Renamed `delete_file_in_dir` to `delete_entry_in_dir` because it can now delete empty directories (breaking change)
- Added `open_long_name_file_in_dir` API, to open files using their Long File Name
- Updated directory iterator callback, to allow bailing out early (breaking change)
- `crc7` function now returns the actual CRC7 value without left-shifting by and XOR-ing by/with 1.
- Bumped `embedded-io` to 0.7
- `CardType::SDHC` renamed to `CardType::SdhcSdxc`
- `CardType` is now inside the `sdcard` module

### Added

- Added `CsdV3` data structure.
- `Csd::new` constructor which creates the CSD from a raw `&[u8; 16]` and also performs a CRC7
  check.
- Added `verify_crc7` function on CSD structures.
- Added `core::error::Error` bounds to device driver error type

## [Version 0.9.0] - 2025-06-08

### Changed

- __Breaking Change__: `VolumeManager` now uses interior-mutability (with a `RefCell`) and so most methods are now `&self`. This also makes it easier to open multiple `File`, `Directory` or `Volume` objects at once.
- __Breaking Change__: The `VolumeManager`, `File`, `Directory` and `Volume` no longer implement `Send` or `Sync`.
- `VolumeManager` uses an interior block cache of 512 bytes, increasing its size by about 520 bytes but hugely reducing stack space required at run-time.
- __Breaking Change__: The `VolumeManager::device` method now takes a callback rather than giving you a reference to the underlying `BlockDevice`
- __Breaking Change__: `Error:LockError` variant added.
- __Breaking Change__: `SearchId` was renamed to `Handle`
- Fixed writing at block start mid-file (previously overwrote subsequent file data with zeros up to the end of the block)

### Added

- `File` now implements the `embedded-io` `Read`, `Write` and `Seek` traits.
- New `iterate_dir_lfn` method on `VolumeManager` and `Directory` - provides decoded Long File Names as `Option<&str>`
- Implement `core::error::Error` for all error types (behind crate feature `core-error` as this raises the MSRV to 1.81)

### Removed

- __Breaking Change__: Removed the `reason: &str` argument from `BlockDevice`

## [Version 0.8.2] - 2025-06-07

### Changed

* Fixed writing at block start mid-file (previously overwrote subsequent file data with zeros up to the end of the block)

## [Version 0.8.1] - 2024-11-03

### Changed

* Second FAT is now updated, if it is present
* When creating a directory `..` now points at the root directory correctly
* The info block containing the free cluster count is now updated when unmounting a FAT32 volume. 

## [Version 0.8.0] - 2024-07-12

### Changed

- Fixed a bug when seeking backwards through files.
- Updated to `heapless-0.8` and `embedded-hal-bus-0.2`.
- No longer panics if the close fails when a `Volume` is dropped - the failure is instead ignored.

### Added

- `File` now has a `flush()` method.
- `File` now has a `close()` method.

### Removed

- __Breaking Change__: Removed `CS` type-param on `SdCard` - now we use the `SpiDevice` chip-select (closing [#126])
- __Breaking Change__: Removed the 74 clock cycle 'init' sequence - now applications must do this

## [Version 0.7.0] - 2024-02-04

### Changed

- __Breaking Change__: `Volume`, `Directory` and `File` are now smart! They hold references to the thing they were made from, and will clean themselves up when dropped. The trade-off is you can can't open multiple volumes, directories or files at the same time.
- __Breaking Change__: Renamed the old types to `RawVolume`, `RawDirectory` and `RawFile`
- __Breaking Change__: Renamed `Error::FileNotFound` to `Error::NotFound`
- Fixed long-standing bug that caused an integer overflow when a FAT32 directory was longer than one cluster ([#74])
- You can now open directories multiple times without error
- Updated to [embedded-hal] 1.0

### Added

- `RawVolume`, `RawDirectory` and `RawFile` types (like the old `Volume`, `Directory` and `File` types)
- New method `make_dir_in_dir`
- Empty strings and `"."` convert to `ShortFileName::this_dir()`
- New API `change_dir` which changes a directory to point to some child directory (or the parent) without opening a new directory.
- Updated 'shell' example to support `mkdir`, `tree` and relative/absolute paths

### Removed

- None

[#126]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/issues/126
[#74]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/issues/74
[embedded-hal]: https://crates.io/crates/embedded-hal

## [Version 0.6.0] - 2023-10-20

### Changed

- Writing to a file no longer flushes file metadata to the Directory Entry.
  Instead closing a file now flushes file metadata to the Directory Entry.
  Requires mutable access to the Volume ([#94]).
- Files now have the correct length when modified, not appended ([#72]).
- Calling `SdCard::get_card_type` will now perform card initialisation ([#87] and [#90]).
- Removed warning about unused arguments.
- Types are now documented at the top level ([#86]).
- Renamed `Cluster` to `ClusterId` and stopped you adding two together

[#72]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/issues/72
[#86]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/issues/86
[#87]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/issues/87
[#90]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/issues/90
[#94]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/issues/94

### Added

- New examples, `append_file`, `create_file`, `delete_file`, `list_dir`, `shell`
- New test cases `tests/directories.rs`, `tests/read_file.rs`

### Removed

- __Breaking Change__: `Controller` alias for `VolumeManager` removed.
- __Breaking Change__: `VolumeManager::open_dir_entry` removed, as it was unsafe to the user to randomly pick a starting cluster.
- Old examples `create_test`, `test_mount`, `write_test`, `delete_test`

## [Version 0.5.0] - 2023-05-20

### Changed

- __Breaking Change__: Renamed `Controller` to `VolumeManager`, to better describe what it does.
- __Breaking Change__: Renamed `SdMmcSpi` to `SdCard`
- __Breaking Change__: `AcquireOpts` now has `use_crc` (which makes it ask for CRCs to be enabled) instead of `require_crc` (which simply allowed the enable-CRC command to fail)
- __Breaking Change__: `SdCard::new` now requires an object that implements the embedded-hal `DelayUs` trait
- __Breaking Change__: Renamed `card_size_bytes` to `num_bytes`, to match `num_blocks`
- More robust card intialisation procedure, with added retries
- Supports building with neither `defmt` nor `log` logging

### Added

- Added `mark_card_as_init` method, if you know the card is initialised and want to skip the initialisation step

### Removed

- __Breaking Change__: Removed `BlockSpi` type - card initialisation now handled as an internal state variable

## [Version 0.4.0] - 2023-01-18

### Changed

- Optionally use [defmt] s/defmt) for logging.
    Controlled by `defmt-log` feature flag.
- __Breaking Change__: Use SPI blocking traits instead to ease SPI peripheral sharing.
  See: <https://github.com/rust-embedded-community/embedded-sdmmc-rs/issues/28>
- Added `Controller::has_open_handles` and `Controller::free` methods.
- __Breaking Change__: Changed interface to enforce correct SD state at compile time.
- __Breaking Change__: Added custom error type for `File` operations.
- Fix `env_logger` pulling in the `std` feature in `log` in library builds.
- Raise the minimum supported Rust version to 1.56.0.
- Code tidy-ups and more documentation.
- Add `MAX_DIRS` and `MAX_FILES` generics to `Controller` to allow an arbitrary numbers of concurrent open directories and files.
- Add new constructor method `Controller::new_with_limits(block_device: D, timesource: T) -> Controller<D, T, MAX_DIRS, MAX_FILES>`
  to create a `Controller` with custom limits.

## [Version 0.3.0] - 2019-12-16

### Changed

- Updated to `v2` embedded-hal traits.
- Added open support for all modes.
- Added write support for files.
- Added `Info_Sector` tracking for FAT32.
- Change directory iteration to look in all the directory's clusters.
- Added `write_test` and `create_test`.
- De-duplicated FAT16 and FAT32 code (<https://github.com/thejpster/embedded-sdmmc-rs/issues/10>)

## [Version 0.2.1] - 2019-02-19

### Changed

- Added `readme=README.md` to `Cargo.toml`

## [Version 0.2.0] - 2019-01-24

### Changed

- Reduce delay waiting for response. Big speed improvements.

## [Version 0.1.1] - 2018-12-23

### Changed

- Can read blocks from an SD Card using an `embedded_hal::SPI` device and a
  `embedded_hal::OutputPin` for Chip Select.
- Can read partition tables and open a FAT32 or FAT16 formatted partition.
- Can open and iterate the root directory of a FAT16 formatted partition.

[Keep a Changelog]: http://keepachangelog.com/en/1.0.0/
[Semantic Versioning]: http://semver.org/spec/v2.0.0.html
[Unreleased]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/embedded-sdmmc-v0.10.0...develop
[Version 0.10.0]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.9.0...embedded-sdmmc-v0.10.0
[Version 0.9.0]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.8.2...v0.9.0
[Version 0.8.2]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.8.1...v0.8.2
[Version 0.8.1]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.8.0...v0.8.1
[Version 0.8.0]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.7.0...v0.8.0
[Version 0.7.0]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.6.0...v0.7.0
[Version 0.6.0]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.5.0...v0.6.0
[Version 0.5.0]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.4.0...v0.5.0
[Version 0.4.0]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.3.0...v0.4.0
[Version 0.3.0]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.2.1...v0.3.0
[Version 0.2.1]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.2.0...v0.2.1
[Version 0.2.0]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/compare/v0.1.1...v0.2.0
[Version 0.1.1]: https://github.com/rust-embedded-community/embedded-sdmmc-rs/releases/tag/v0.1.1
