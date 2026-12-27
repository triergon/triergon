//! The profiles' mapping tables and byte classes, laid out at compile time.

// GBK receiver as tag 0 saves one instruction per packet, and strict GBK
// and Big5 form one range for table fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    ReceiverGbk,
    Gbk,
    Big5,
    ReceiverBig5,
    Windows950,
    ShiftJis,
    Windows932,
    ReceiverShiftJis,
    EucKr,
    Windows949,
    ReceiverEucKrC1,
}

impl Kind {
    /// Every profile, in declaration order.
    const ALL: [Self; 11] = [
        Self::ReceiverGbk,
        Self::Gbk,
        Self::Big5,
        Self::ReceiverBig5,
        Self::Windows950,
        Self::ShiftJis,
        Self::Windows932,
        Self::ReceiverShiftJis,
        Self::EucKr,
        Self::Windows949,
        Self::ReceiverEucKrC1,
    ];

    /// The profile's mapping table: sorted fixed-width records of a two-byte
    /// wire code and a two-byte scalar.
    const fn table(self) -> &'static [u8] {
        match self {
            Self::Gbk => include_bytes!("../mapping-data/gbk.bin"),
            Self::Big5 => include_bytes!("../mapping-data/big5.bin"),
            Self::ShiftJis | Self::Windows932 => include_bytes!("../mapping-data/windows932.bin"),
            Self::EucKr | Self::Windows949 => include_bytes!("../mapping-data/windows949.bin"),
            Self::Windows950 => include_bytes!("../mapping-data/windows950.bin"),
            Self::ReceiverBig5 => include_bytes!("../mapping-data/receiver_big5.bin"),
            Self::ReceiverEucKrC1 => include_bytes!("../mapping-data/receiver_euc_kr.bin"),
            Self::ReceiverGbk => include_bytes!("../mapping-data/receiver_gbk.bin"),
            Self::ReceiverShiftJis => include_bytes!("../mapping-data/receiver_shift_jis.bin"),
        }
    }

    /// The last byte the profile decodes as itself although its table does
    /// not hold it: ASCII's, Shift_JIS's 0x80, or the receiver EUC-KR's C1
    /// control 0x9F.
    const fn as_itself(self) -> u8 {
        match self {
            Self::ShiftJis => 0x80,
            Self::ReceiverEucKrC1 => 0x9f,
            _ => 0x7f,
        }
    }

    /// The inclusive ranges of the bytes that may lead a pair. Big5's are
    /// those of its standard part; the decoder takes the supplement's, 0x81 to
    /// 0xA0 and 0xFA to 0xFE, with what else lies outside its table.
    const fn lead_ranges(self) -> &'static [(u8, u8)] {
        match self {
            Self::ShiftJis | Self::Windows932 => &[(0x81, 0x9f), (0xe0, 0xfc)],
            Self::ReceiverShiftJis => &[(0x81, 0x9f), (0xe0, 0xef)],
            Self::Big5 | Self::ReceiverBig5 => &[(0xa1, 0xf9)],
            Self::Gbk | Self::ReceiverGbk | Self::EucKr | Self::Windows949 | Self::Windows950 => {
                &[(0x81, 0xfe)]
            }
            Self::ReceiverEucKrC1 => &[(0xa1, 0xfe)],
        }
    }

    /// The inclusive ranges of the bytes that may follow a lead byte.
    const fn trail_ranges(self) -> &'static [(u8, u8)] {
        match self {
            Self::ShiftJis | Self::Windows932 | Self::ReceiverShiftJis => {
                &[(0x40, 0x7e), (0x80, 0xfc)]
            }
            Self::Big5 | Self::Windows950 | Self::ReceiverBig5 => &[(0x40, 0x7e), (0xa1, 0xfe)],
            Self::Gbk | Self::ReceiverGbk => &[(0x40, 0x7e), (0x80, 0xfe)],
            Self::EucKr => &[(0x41, 0xfe)],
            Self::Windows949 => &[(0x41, 0x5a), (0x61, 0x7a), (0x81, 0xfe)],
            Self::ReceiverEucKrC1 => &[(0xa1, 0xfe)],
        }
    }

    // The decoder asks for no ASCII byte. A byte beyond it is searched for
    // among the profile's records of such bytes and a pair among its pairs: at
    // most 16 binary-search comparisons; no allocation.
    //
    // Out of line, as are `lead` and `trail`: inlined, any of them makes the
    // decoder's step dearer for every character, ASCII included.
    #[inline(never)]
    pub(super) fn lookup(self, code: u16) -> Option<char> {
        let Span {
            as_itself,
            bytes,
            pairs,
            end,
        } = SPANS[self as usize];
        let (mut low, mut high) = if let Ok(byte) = u8::try_from(code) {
            if byte <= as_itself {
                return Some(char::from(byte));
            }
            (bytes, pairs)
        } else {
            (pairs, end)
        };
        while low < high {
            let mid = low + (high - low) / 2;
            let at = mid * 4;
            let key = u16::from_be_bytes([TABLES[at], TABLES[at + 1]]);
            match key.cmp(&code) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => {
                    return char::from_u32(u32::from(u16::from_be_bytes([
                        TABLES[at + 2],
                        TABLES[at + 3],
                    ])));
                }
            }
        }
        None
    }

    /// Whether `byte` may lead a pair.
    #[inline(never)]
    pub(super) fn lead(self, byte: u8) -> bool {
        CLASSES[self as usize][usize::from(byte)] & LEAD != 0
    }

    /// Whether `byte` may follow a lead byte.
    #[inline(never)]
    pub(super) fn trail(self, byte: u8) -> bool {
        CLASSES[self as usize][usize::from(byte)] & TRAIL != 0
    }

    /// The character of a [`Big5`](Self::Big5) code in plane 2.
    pub(super) fn big5_plane2(code: u16) -> Option<char> {
        let (records, _) = include_bytes!("../mapping-data/big5_plane2.bin").as_chunks::<4>();
        let at = records
            .binary_search_by_key(&code, |&[lead, trail, ..]| {
                u16::from_be_bytes([lead, trail])
            })
            .ok()?;
        let [_, _, high, low] = records[at];
        char::from_u32(0x2_0000 | u32::from(u16::from_be_bytes([high, low])))
    }

    /// Whether the profile decodes some input its table and lead bytes
    /// refuse, which [`outside_table`](super::MultibyteDecoder::outside_table)
    /// takes.
    pub(super) const fn decodes_outside_table(self) -> bool {
        matches!(self, Self::Big5 | Self::Gbk)
    }
}

/// The code point of a four-byte GB18030 pointer, by the Encoding Standard's
/// index of ranges: pointer 7457 is U+E7C7, the pointers from 189000 to 1237575
/// are U+10000 onwards, and those between 39420 and 188999 or beyond are none.
pub(super) fn gb18030_ranges(pointer: u32) -> Option<char> {
    if pointer == 7457 {
        return Some('\u{e7c7}');
    }
    if (39_420..189_000).contains(&pointer) || pointer > 1_237_575 {
        return None;
    }
    if pointer >= 189_000 {
        return char::from_u32(0x1_0000 + pointer - 189_000);
    }
    let (ranges, _) = include_bytes!("../mapping-data/gb18030_ranges.bin").as_chunks::<4>();
    let at = ranges
        .partition_point(|&[high, low, ..]| u32::from(u16::from_be_bytes([high, low])) <= pointer);
    let [high, low, code_high, code_low] = ranges[at.checked_sub(1)?];
    let offset = u32::from(u16::from_be_bytes([high, low]));
    char::from_u32(u32::from(u16::from_be_bytes([code_high, code_low])) + pointer - offset)
}

const PROFILES: usize = Kind::ALL.len();

/// Every profile's table, each table once, one after another. A profile's
/// records are found by an index into it, which needs neither a jump on the
/// profile nor a relocation of the binary, as a slice per profile would.
static TABLES: [u8; LAYOUT.len] = {
    let mut tables = [0; LAYOUT.len];
    let mut index = 0;
    while index < PROFILES {
        let table = Kind::ALL[index].table();
        let (_, rest) = tables.split_at_mut(LAYOUT.starts[index]);
        rest.split_at_mut(table.len()).0.copy_from_slice(table);
        index += 1;
    }
    tables
};

/// Each profile's [`Span`], in [`Kind::ALL`]'s order.
static SPANS: [Span; PROFILES] = LAYOUT.spans;

/// Where a profile's records lie in [`TABLES`], counted in records: those of
/// ASCII bytes, those of bytes beyond ASCII and those of pairs follow each
/// other.
#[derive(Clone, Copy)]
struct Span {
    /// [`Kind::as_itself`].
    as_itself: u8,
    /// The first record of a byte beyond ASCII.
    bytes: usize,
    /// The first record of a pair.
    pairs: usize,
    /// The end of the profile's records.
    end: usize,
}

/// Where each profile's table starts in [`TABLES`], and the length of it.
struct Layout {
    spans: [Span; PROFILES],
    /// The byte at which each profile's table starts.
    starts: [usize; PROFILES],
    len: usize,
}

const LAYOUT: Layout = {
    let mut layout = Layout {
        spans: [Span {
            as_itself: 0,
            bytes: 0,
            pairs: 0,
            end: 0,
        }; PROFILES],
        starts: [0; PROFILES],
        len: 0,
    };
    let mut index = 0;
    while index < PROFILES {
        let profile = Kind::ALL[index];
        assert!(profile as usize == index, "Kind::ALL out of order");
        let table = profile.table();
        let mut earlier = 0;
        while earlier < index && !same_bytes(Kind::ALL[earlier].table(), table) {
            earlier += 1;
        }
        let start = if earlier < index {
            layout.starts[earlier]
        } else {
            layout.len += table.len();
            layout.len - table.len()
        };
        let (first, records) = (start / 4, table.len() / 4);
        let mut bytes = 0;
        while bytes < records && table[bytes * 4] == 0 && table[bytes * 4 + 1] < 0x80 {
            bytes += 1;
        }
        let mut pairs = bytes;
        while pairs < records && table[pairs * 4] == 0 {
            pairs += 1;
        }
        layout.starts[index] = start;
        layout.spans[index] = Span {
            as_itself: profile.as_itself(),
            bytes: first + bytes,
            pairs: first + pairs,
            end: first + records,
        };
        index += 1;
    }
    layout
};

const fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut at = 0;
    while at < a.len() {
        if a[at] != b[at] {
            return false;
        }
        at += 1;
    }
    true
}

/// Each profile's classes of every byte, [`LEAD`] and [`TRAIL`], in
/// [`Kind::ALL`]'s order: a test of a byte is a load, whichever
/// the profile.
static CLASSES: [[u8; 256]; PROFILES] = {
    let mut classes = [[0; 256]; PROFILES];
    let mut index = 0;
    while index < PROFILES {
        let profile = Kind::ALL[index];
        mark(&mut classes[index], profile.lead_ranges(), LEAD);
        mark(&mut classes[index], profile.trail_ranges(), TRAIL);
        index += 1;
    }
    classes
};

/// The class of a byte that may lead a pair.
const LEAD: u8 = 1;
/// The class of a byte that may follow a lead byte.
const TRAIL: u8 = 2;

const fn mark(classes: &mut [u8; 256], ranges: &[(u8, u8)], class: u8) {
    let mut range = 0;
    while range < ranges.len() {
        let (first, last) = ranges[range];
        let mut byte = first as usize;
        while byte <= last as usize {
            classes[byte] |= class;
            byte += 1;
        }
        range += 1;
    }
}
