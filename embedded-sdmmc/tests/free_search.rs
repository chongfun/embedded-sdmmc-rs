//! How much of the FAT is read to find free clusters.

use core::cell::Cell;

use embedded_sdmmc::{Block, BlockCount, BlockDevice, BlockIdx, Mode, VolumeIdx, VolumeManager};

mod utils;

/// A disk that counts the blocks read from it.
struct Counting<D> {
    disk: D,
    reads: Cell<usize>,
}

impl<D: BlockDevice> BlockDevice for Counting<D> {
    type Error = D::Error;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), Self::Error> {
        self.reads.set(self.reads.get() + blocks.len());
        self.disk.read(blocks, start)
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), Self::Error> {
        self.disk.write(blocks, start)
    }

    fn num_blocks(&self) -> Result<BlockCount, Self::Error> {
        self.disk.num_blocks()
    }
}

const FILES: usize = 30;

/// Writes `FILES` small files, then one of `large` clusters after them, and
/// returns the reads it takes to replace the small ones in one mount. Each
/// changes from 3 clusters to `clusters(file)`.
fn reads_to_replace(large: usize, clusters: impl Fn(usize) -> usize) -> usize {
    let disk = utils::make_block_device(utils::DISK_SOURCE).expect("disk image");
    let mut bpb = [Block::new(), Block::new()];
    disk.read(&mut bpb[..1], BlockIdx(0)).expect("read MBR");
    let start = u32::from_le_bytes(bpb[0][470..474].try_into().unwrap());
    disk.read(&mut bpb[1..], BlockIdx(start)).expect("read BPB");
    let cluster_bytes = usize::from(bpb[1][13]) * Block::LEN;

    let disk = Counting {
        disk,
        reads: Cell::new(0),
    };
    let manager: VolumeManager<_, _, 4, 4, 1> =
        VolumeManager::new_with_limits(disk, utils::make_time_source(), 0xAA00_0000);
    let write = |name: &str, clusters: usize| {
        let volume = manager.open_volume(VolumeIdx(1)).expect("open volume");
        let root = volume.open_root_dir().expect("open root");
        let file = root
            .open_file_in_dir(name, Mode::ReadWriteCreateOrTruncate)
            .expect("open");
        file.write(&vec![7; clusters * cluster_bytes])
            .expect("write");
        file.close().expect("close");
    };
    for file in 0..FILES {
        write(&format!("S{file}.BIN"), 3);
    }
    if large > 0 {
        write("LARGE.BIN", large);
    }

    let before = manager.device(|disk| disk.reads.get());
    let volume = manager.open_volume(VolumeIdx(1)).expect("open volume");
    let root = volume.open_root_dir().expect("open root");
    for at in 0..FILES {
        let file = root
            .open_file_in_dir(
                format!("S{at}.BIN").as_str(),
                Mode::ReadWriteCreateOrTruncate,
            )
            .expect("open");
        file.write(&vec![8; clusters(at) * cluster_bytes])
            .expect("write");
        file.close().expect("close");
    }
    manager.device(|disk| disk.reads.get()) - before
}

/// Replacing files must not read past the same full clusters for each one. The
/// second pass allowed covers moving between the FAT on either side of them.
#[test]
fn a_large_file_is_searched_past_once() {
    const LARGE: usize = 80_000;
    // 128 FAT32 entries in a block.
    let once = LARGE / 128 + 1;
    for (name, clusters) in [
        ("same", (|_| 3) as fn(usize) -> usize),
        ("longer", |_| 4),
        ("shorter", |_| 2),
        ("mixed", |at| 4 - at % 3),
    ] {
        let alone = reads_to_replace(0, clusters);
        let after = reads_to_replace(LARGE, clusters);
        assert!(
            after <= alone + 2 * once,
            "{name}: {after} reads, {alone} with no large file"
        );
    }
}

/// Files made, replaced and deleted in a full volume keep their own bytes, so
/// no cluster was given out twice, and every freed cluster is found again.
#[test]
fn a_full_volume_gives_out_each_free_cluster_once() {
    for volume in [0, 1] {
        let disk = utils::make_block_device(utils::DISK_SOURCE).expect("disk image");
        let mut blocks = [Block::new()];
        disk.read(&mut blocks, BlockIdx(0)).expect("read MBR");
        let entry = 446 + 16 * volume + 8;
        let start = u32::from_le_bytes(blocks[0][entry..entry + 4].try_into().unwrap());
        disk.read(&mut blocks, BlockIdx(start)).expect("read BPB");
        let cluster_bytes = usize::from(blocks[0][13]) * Block::LEN;

        let manager: VolumeManager<_, _, 4, 4, 1> =
            VolumeManager::new_with_limits(disk, utils::make_time_source(), 0xAA00_0000);
        let mounted = manager.open_volume(VolumeIdx(volume)).expect("open volume");
        let root = mounted.open_root_dir().expect("open root");
        // Writes until the volume is full or `clusters` are written.
        let write = |name: &str, fill: u8, clusters: usize| {
            let file = root
                .open_file_in_dir(name, Mode::ReadWriteCreateOrTruncate)
                .expect("open");
            let cluster = vec![fill; cluster_bytes];
            let written = (0..clusters)
                .take_while(|_| file.write(&cluster).is_ok())
                .count();
            file.close().expect("close");
            written
        };

        const SMALL: usize = 12;
        let mut files = [(0u8, 0usize); SMALL];
        for (at, file) in files.iter_mut().enumerate() {
            *file = (at as u8, write(&format!("S{at}.BIN"), at as u8, 5));
        }
        let rest = write("REST.BIN", 0xEE, usize::MAX);
        assert!(rest > 1000, "the volume had room for {rest} clusters");

        let mut free = 0;
        let mut random = 0x2545_F491u32;
        let mut next = |below: usize| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            random as usize % below
        };
        for round in 0..400 {
            let at = next(SMALL);
            let name = format!("S{at}.BIN");
            let fill = (round % 200) as u8;
            let want = 1 + next(9);
            if next(4) == 0 {
                root.delete_entry_in_dir(name.as_str()).expect("delete");
                free += files[at].1;
                files[at] = (0, 0);
                write(&name, fill, 0);
            }
            free += files[at].1;
            let written = write(&name, fill, want);
            assert_eq!(written, want.min(free), "round {round}, {free} free");
            free -= written;
            files[at] = (fill, written);
        }

        for (at, (fill, clusters)) in files.into_iter().enumerate() {
            let file = root
                .open_file_in_dir(format!("S{at}.BIN").as_str(), Mode::ReadOnly)
                .expect("open");
            let mut bytes = vec![0; 16 * cluster_bytes];
            let read = file.read(&mut bytes).unwrap_or(0);
            assert_eq!(read, clusters * cluster_bytes, "S{at}.BIN");
            assert!(bytes[..read].iter().all(|byte| *byte == fill), "S{at}.BIN");
        }
        let file = root
            .open_file_in_dir("REST.BIN", Mode::ReadOnly)
            .expect("open");
        let mut bytes = vec![0; 64 * cluster_bytes];
        while !file.is_eof() {
            let read = file.read(&mut bytes).expect("read");
            assert!(bytes[..read].iter().all(|byte| *byte == 0xEE), "REST.BIN");
        }
    }
}
