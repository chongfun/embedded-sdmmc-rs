//! The driver remembers places along a file's cluster chain, so that a seek
//! backwards need not follow the chain from its start. These tests check
//! every seek against a plain walk of the chain.

use std::{cell::RefCell, rc::Rc};

use embedded_sdmmc::{
    Block, BlockCount, BlockDevice, BlockIdx, ClusterId, Error, File, Mode, VolumeIdx,
    VolumeManager,
};

mod utils;

#[derive(Debug, thiserror::Error)]
#[error("no such error")]
struct Never;

/// The test image in memory, with a list of the blocks read. Clones are the
/// same disk.
#[derive(Clone)]
struct Disk {
    blocks: Rc<RefCell<Vec<Block>>>,
    reads: Rc<RefCell<Vec<u32>>>,
}

impl BlockDevice for Disk {
    type Error = Never;

    fn read(&self, blocks: &mut [Block], start: BlockIdx) -> Result<(), Never> {
        let from = start.0 as usize;
        blocks.clone_from_slice(&self.blocks.borrow()[from..from + blocks.len()]);
        self.reads.borrow_mut().push(start.0);
        Ok(())
    }

    fn write(&self, blocks: &[Block], start: BlockIdx) -> Result<(), Never> {
        let from = start.0 as usize;
        self.blocks.borrow_mut()[from..from + blocks.len()].clone_from_slice(blocks);
        Ok(())
    }

    fn num_blocks(&self) -> Result<BlockCount, Never> {
        Ok(BlockCount(self.blocks.borrow().len() as u32))
    }
}

type Manager = VolumeManager<Disk, utils::TestTimeSource, 8, 8, 1>;
type OpenFile<'a> = File<'a, Disk, utils::TestTimeSource, 8, 8, 1>;

/// One partition of a disk, by its boot sector.
struct Part {
    disk: Disk,
    fat32: bool,
    fat: u32,
    fat_blocks: u32,
    cluster_blocks: u32,
    /// The block cluster 2 starts at.
    data: u32,
}

impl Part {
    fn new(blocks: &[Block], partition: usize) -> Part {
        let u16_at = |b: &Block, at: usize| u32::from(u16::from_le_bytes([b[at], b[at + 1]]));
        let u32_at = |b: &Block, at: usize| u16_at(b, at) | (u16_at(b, at + 2) << 16);
        let start = u32_at(&blocks[0], 446 + 16 * partition + 8);
        let bpb = &blocks[start as usize];
        let fat32 = u16_at(bpb, 22) == 0;
        let fat_blocks = if fat32 {
            u32_at(bpb, 36)
        } else {
            u16_at(bpb, 22)
        };
        let fat = start + u16_at(bpb, 14);
        Part {
            disk: Disk {
                blocks: Rc::new(RefCell::new(blocks.to_vec())),
                reads: Rc::default(),
            },
            fat32,
            fat,
            fat_blocks,
            cluster_blocks: u32::from(bpb[13]),
            data: fat + fat_blocks * u32::from(bpb[16]) + u16_at(bpb, 17) / 16,
        }
    }

    fn cluster_len(&self) -> usize {
        self.cluster_blocks as usize * Block::LEN
    }

    fn manager(&self) -> Manager {
        VolumeManager::new_with_limits(self.disk.clone(), utils::make_time_source(), 0xAA)
    }

    fn is_fat(&self, block: u32) -> bool {
        (self.fat..self.fat + self.fat_blocks).contains(&block)
    }

    /// The FAT block that links `cluster` to the next one.
    fn fat_block(&self, cluster: u32) -> u32 {
        self.fat + cluster / if self.fat32 { 128 } else { 256 }
    }

    /// The file's clusters, from a walk that no open file takes part in.
    fn chain(&self, name: &str) -> Vec<u32> {
        let manager = self.manager();
        let volume = manager
            .open_raw_volume(VolumeIdx(usize::from(self.fat32)))
            .expect("volume");
        let root = manager
            .open_root_dir(volume)
            .expect("root")
            .to_directory(&manager);
        let first = root.find_directory_entry(name).expect("entry").cluster;
        let mut chain = vec![first.value()];
        while let Some(next) = root
            .next_cluster_in_chain(ClusterId::new(chain[chain.len() - 1]))
            .expect("walk")
        {
            chain.push(next.value());
        }
        chain
    }

    /// Seek all over `file` and check that each read is of the block the
    /// chain puts there, and of `bytes`. Returns the FAT reads this took, and
    /// the FAT sectors that walks from the file's start would have crossed.
    fn check(&self, file: &OpenFile<'_>, chain: &[u32], bytes: &[u8]) -> (usize, usize) {
        assert_eq!(file.length() as usize, bytes.len());
        let (mut taken, mut plain) = (0, 0);
        let mut random = 1u32;
        for turn in 0..300 {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let mut at = (random >> 8) as usize % (bytes.len() - Block::LEN);
            let whole = turn % 3 == 0;
            if whole {
                at -= at % Block::LEN;
            }
            self.disk.reads.take();
            file.seek_from_start(at as u32).expect("seek");
            if whole {
                let mut block = [Block::new()];
                file.read_blocks(&mut block).expect("read");
                assert_eq!(block[0][..], bytes[at..at + Block::LEN], "at {at}");
            } else {
                let mut part = [0u8; 1];
                file.read(&mut part).expect("read");
                assert_eq!(part[0], bytes[at], "at {at}");
            }
            let index = at / self.cluster_len();
            let block = self.data
                + (chain[index] - 2) * self.cluster_blocks
                + (at % self.cluster_len() / Block::LEN) as u32;
            for read in self.disk.reads.take() {
                if self.is_fat(read) {
                    taken += 1;
                } else {
                    assert_eq!(read, block, "at {at}");
                }
            }
            let mut crossed: Vec<u32> = chain[..index].iter().map(|c| self.fat_block(*c)).collect();
            crossed.dedup();
            plain += crossed.len();
        }
        (taken, plain)
    }
}

fn image() -> Vec<Block> {
    let device = utils::make_block_device(utils::DISK_SOURCE).expect("disk image");
    let mut blocks = vec![Block::new(); device.num_blocks().expect("size").0 as usize];
    device.read(&mut blocks, BlockIdx(0)).expect("read it");
    blocks
}

fn body(seed: usize, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i * 7 + i / 512 + i / 65_536 + seed) as u8)
        .collect()
}

/// Grow two files in turns, a cluster at a time, so neither has two clusters
/// together.
fn interleave(a: &OpenFile<'_>, b: &OpenFile<'_>, bytes: (&[u8], &[u8]), step: usize) {
    for (one, two) in bytes.0.chunks(step).zip(bytes.1.chunks(step)) {
        a.write(one).expect("write");
        b.write(two).expect("write");
    }
}

#[test]
fn random_seeks_land_where_a_plain_walk_does() {
    let image = image();
    for partition in 0..2 {
        let part = Part::new(&image, partition);
        let step = part.cluster_len();
        let manager = part.manager();
        let volume = manager
            .open_raw_volume(VolumeIdx(partition))
            .expect("volume");
        let root = manager
            .open_root_dir(volume)
            .expect("root")
            .to_directory(&manager);
        let open = |name: &str, mode| root.open_file_in_dir(name, mode).expect("open");

        let (mut a, b) = (body(1, 600 * step), body(2, 600 * step));
        let one = open("A.DAT", Mode::ReadWriteCreate);
        let two = open("B.DAT", Mode::ReadWriteCreate);
        interleave(&one, &two, (&a, &b), step);
        two.close().expect("close");
        one.flush().expect("flush");
        let chain = part.chain("A.DAT");
        assert!(chain.windows(2).all(|pair| pair[1] != pair[0] + 1));
        let (taken, plain) = part.check(&one, &chain, &a);
        assert!(taken * 2 < plain, "{taken} FAT reads, {plain} plain");

        // Append through the open file, after another file took the room next
        // to its end.
        let c = body(3, 41 * step);
        let three = open("C.DAT", Mode::ReadWriteCreate);
        let more = body(4, 40 * step + 700);
        one.seek_from_end(0).expect("seek");
        interleave(&one, &three, (&more, &c), step);
        a.extend(&more);
        one.flush().expect("flush");
        part.check(&one, &part.chain("A.DAT"), &a);
        one.close().expect("close");

        // Truncate it, and let another file take its old clusters.
        let a = body(5, 300 * step + 90);
        let one = open("A.DAT", Mode::ReadWriteTruncate);
        interleave(&three, &one, (&body(6, 301 * step), &a), step);
        one.flush().expect("flush");
        part.check(&one, &part.chain("A.DAT"), &a);
    }
}

/// `read_blocks` must leave checkpoints too, since most of a large file is
/// read that way.
#[test]
fn whole_block_reads_leave_checkpoints() {
    let image = image();
    for partition in 0..2 {
        let part = Part::new(&image, partition);
        let step = part.cluster_len();
        let manager = part.manager();
        let volume = manager
            .open_raw_volume(VolumeIdx(partition))
            .expect("volume");
        let root = manager
            .open_root_dir(volume)
            .expect("root")
            .to_directory(&manager);
        let (a, b) = (body(1, 600 * step), body(2, 600 * step));
        let one = root
            .open_file_in_dir("A.DAT", Mode::ReadWriteCreate)
            .expect("open");
        let two = root
            .open_file_in_dir("B.DAT", Mode::ReadWriteCreate)
            .expect("open");
        interleave(&one, &two, (&a, &b), step);
        one.close().expect("close");
        two.close().expect("close");

        let one = root
            .open_file_in_dir("A.DAT", Mode::ReadOnly)
            .expect("open");
        let mut blocks = vec![Block::new(); part.cluster_blocks as usize];
        for _ in 0..600 {
            one.read_blocks(&mut blocks).expect("read");
        }
        // A plain walk back to here crosses several FAT sectors.
        part.disk.reads.take();
        one.seek_from_start(500 * step as u32).expect("seek");
        one.read_blocks(&mut blocks).expect("read");
        assert_eq!(blocks[0][..], a[500 * step..500 * step + Block::LEN]);
        let fat = part.disk.reads.take();
        let fat = fat.iter().filter(|at| part.is_fat(**at)).count();
        assert!(fat <= 2, "partition {partition}: {fat} FAT reads");
    }
}

/// Writing or appending clusters must record checkpoints without wiping
/// earlier ones, so the first backward seek right after a growing write uses
/// them.
#[test]
fn growing_writes_keep_checkpoints() {
    let image = image();
    for partition in 0..2 {
        let part = Part::new(&image, partition);
        let step = part.cluster_len();
        let manager = part.manager();
        let volume = manager
            .open_raw_volume(VolumeIdx(partition))
            .expect("volume");
        let root = manager
            .open_root_dir(volume)
            .expect("root")
            .to_directory(&manager);
        let (a, b) = (body(1, 600 * step), body(2, 600 * step));
        let one = root
            .open_file_in_dir("A.DAT", Mode::ReadWriteCreate)
            .expect("open");
        let two = root
            .open_file_in_dir("B.DAT", Mode::ReadWriteCreate)
            .expect("open");
        interleave(&one, &two, (&a, &b), step);
        two.close().expect("close");

        // Immediately seek back after the sequential write, before any read
        // pass has had a chance to rebuild the table.
        part.disk.reads.take();
        let mut byte = [0u8; 1];
        one.seek_from_start(500 * step as u32).expect("seek");
        one.read(&mut byte).expect("read");
        assert_eq!(byte[0], a[500 * step]);
        let fat = part.disk.reads.take();
        let fat = fat.iter().filter(|at| part.is_fat(**at)).count();
        assert!(
            fat <= 2,
            "partition {partition} after write: {fat} FAT reads"
        );

        // Appending another cluster must not wipe the table either.
        one.seek_from_end(0).expect("seek");
        one.write(&body(3, step)).expect("append");
        part.disk.reads.take();
        one.seek_from_start(500 * step as u32).expect("seek");
        one.read(&mut byte).expect("read");
        assert_eq!(byte[0], a[500 * step]);
        let fat = part.disk.reads.take();
        let fat = fat.iter().filter(|at| part.is_fat(**at)).count();
        assert!(
            fat <= 2,
            "partition {partition} after append: {fat} FAT reads"
        );
    }
}

/// Seeks must follow the chain as it is now, after something other than the
/// open file has changed it.
#[test]
fn a_changed_chain_is_followed_afresh() {
    let image = image();
    for partition in 0..2 {
        for through_device in [true, false] {
            let part = Part::new(&image, partition);
            let step = part.cluster_len();
            let manager = part.manager();
            let volume = manager
                .open_raw_volume(VolumeIdx(partition))
                .expect("volume");
            let root = manager
                .open_root_dir(volume)
                .expect("root")
                .to_directory(&manager);
            let a = body(1, 20 * step);
            let file = root
                .open_file_in_dir("A.DAT", Mode::ReadWriteCreate)
                .expect("open");
            file.write(&a).expect("write");
            file.flush().expect("flush");
            let chain = part.chain("A.DAT");
            let read_at = |at: usize| {
                let mut byte = [0u8; 1];
                file.seek_from_start(at as u32).expect("seek");
                file.read(&mut byte).map(|_| byte[0])
            };
            // Go back to the first cluster, pass every one, and go back again.
            for index in [0, 19, 0] {
                assert_eq!(read_at(index * step).expect("read"), a[index * step]);
            }

            if through_device {
                // Take the sixth cluster out of the chain.
                manager.device(|disk| {
                    let at = part.fat_block(chain[4]) as usize;
                    let block = &mut disk.blocks.borrow_mut()[at];
                    if part.fat32 {
                        let at = chain[4] as usize % 128 * 4;
                        block[at..at + 4].copy_from_slice(&chain[6].to_le_bytes());
                    } else {
                        let at = chain[4] as usize % 256 * 2;
                        block[at..at + 2].copy_from_slice(&(chain[6] as u16).to_le_bytes());
                    }
                });
                assert_eq!(read_at(10 * step).expect("read"), a[11 * step]);
            } else {
                root.free_cluster(ClusterId::new(chain[5])).expect("free");
                let read = read_at(10 * step);
                assert!(
                    matches!(read, Err(Error::UnterminatedFatChain | Error::EndOfFile)),
                    "{read:?}"
                );
            }
        }
    }
}
