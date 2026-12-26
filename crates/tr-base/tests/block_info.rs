use tr_base::block_info::{BLOCK_SIZE, BlockInfo, Location};

const BLOCKS_PER_PIECE: u32 = 4;
const PIECE_SIZE: u32 = BLOCK_SIZE * BLOCKS_PER_PIECE;
const PIECE_COUNT: u32 = 5;
/// The last piece holds a single byte.
const TOTAL_SIZE: u64 = PIECE_SIZE as u64 * (PIECE_COUNT as u64 - 1) + 1;

fn info() -> BlockInfo {
    BlockInfo::new(TOTAL_SIZE, PIECE_SIZE)
}

/// Checks every field, since `Location` equality only compares bytes.
fn assert_location(byte: u64, location: Location) {
    assert_eq!(byte, location.byte);
    assert_eq!(byte / u64::from(BLOCK_SIZE), u64::from(location.block));
    assert_eq!(
        byte % u64::from(BLOCK_SIZE),
        u64::from(location.block_offset)
    );
    assert_eq!(byte / u64::from(PIECE_SIZE), u64::from(location.piece));
    assert_eq!(
        byte % u64::from(PIECE_SIZE),
        u64::from(location.piece_offset)
    );
}

#[test]
fn even_size() {
    let total = u64::from(PIECE_SIZE) * 4;
    let info = BlockInfo::new(total, PIECE_SIZE);
    assert_eq!(16 * 1024, BLOCK_SIZE);
    assert_eq!(BLOCK_SIZE, info.block_size(info.block_count() - 1));
    assert_eq!(4, info.piece_count());
    assert_eq!(PIECE_SIZE, info.piece_size(3));
    assert_eq!(PIECE_SIZE, info.standard_piece_size());
    assert_eq!(total, info.total_size());
}

#[test]
fn unknown_layout() {
    let info = BlockInfo::new(0, 0);
    assert_eq!(0, info.piece_count());
    assert_eq!(0, info.block_count());
    assert_eq!(0, info.standard_piece_size());
    assert_eq!(0, info.total_size());
    assert_eq!(0..0, info.block_span_for_piece(0));
    assert_eq!(0..0, info.byte_span_for_piece(0));
}

#[test]
fn odd_size() {
    let info = info();
    assert_eq!(PIECE_COUNT, info.piece_count());
    assert_eq!(TOTAL_SIZE, info.total_size());
    assert_eq!(PIECE_SIZE, info.piece_size(PIECE_COUNT - 2));
    assert_eq!(1, info.piece_size(PIECE_COUNT - 1));
    assert_eq!(BLOCK_SIZE, info.block_size(info.block_count() - 2));
    assert_eq!(1, info.block_size(info.block_count() - 1));
}

#[test]
fn spans() {
    let info = info();
    assert_eq!(0..4, info.block_span_for_piece(0));
    assert_eq!(12..16, info.block_span_for_piece(3));
    assert_eq!(16..17, info.block_span_for_piece(4));

    let block = u64::from(BLOCK_SIZE);
    let piece = u64::from(PIECE_SIZE);
    assert_eq!(0..block, info.byte_span_for_block(0));
    assert_eq!(
        TOTAL_SIZE - 1..TOTAL_SIZE,
        info.byte_span_for_block(info.block_count() - 1)
    );
    assert_eq!(
        block..block * 3 / 2,
        info.byte_span_for_request(0, BLOCK_SIZE, BLOCK_SIZE / 2)
    );
    assert_eq!(
        piece * 2 - 1..piece * 2,
        info.byte_span_for_request(1, PIECE_SIZE - 1, 1)
    );
    assert_eq!(TOTAL_SIZE - 1..TOTAL_SIZE, info.byte_span_for_piece(4));
}

#[test]
fn locations() {
    let info = info();
    let block = u64::from(BLOCK_SIZE);
    let piece = u64::from(PIECE_SIZE);

    for byte in [0, 1, block - 1, block, block + 1, piece - 1, piece] {
        assert_location(byte, info.byte_loc(byte));
    }
    for (index, first) in [(0, 0), (2, block * 2), (4, piece)] {
        assert_location(first, info.block_loc(index));
        assert_location(first + block - 1, info.block_last_loc(index));
    }
    for index in 0..PIECE_COUNT {
        assert_location(piece * u64::from(index), info.piece_loc(index, 0));
        assert_eq!(
            info.block_loc(index * BLOCKS_PER_PIECE),
            info.piece_loc(index, 0)
        );
    }
    for offset in [PIECE_SIZE - 1, PIECE_SIZE, PIECE_SIZE + 1] {
        assert_location(u64::from(offset), info.piece_loc(0, offset));
    }
    assert_eq!(TOTAL_SIZE - 1, info.piece_last_loc(4).byte);
}
