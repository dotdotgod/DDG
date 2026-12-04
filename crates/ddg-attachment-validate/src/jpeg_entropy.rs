//! Verify the entropy Zune can otherwise recover by zero-filling at a marker.
//! T.81 F.2/G.1: consume the exact block grid, including run lengths and
//! refinement bits, without reconstructing coefficient values or pixels.

use crate::{Error, check_dimensions};
use Error::InvalidImage as Invalid;

pub(super) fn verify(bytes: &[u8]) -> Result<(u32, u32), Error> {
    let mut input = bytes.strip_prefix(b"\xff\xd8").ok_or(Invalid)?;
    let mut frame: Option<Frame> = None;
    let mut tables = Tables::default();
    let mut interval = 0;
    loop {
        let marker = marker(&mut input)?;
        match marker {
            0xd9 => {
                let frame = frame.ok_or(Invalid)?;
                // Sequential scans must cover every component; progressive scans
                // must at least initialize DC for every component.
                if !input.is_empty() || frame.components.iter().any(|c| c.approx[0] < 0) {
                    return Err(Invalid);
                }
                return Ok((frame.width, frame.height));
            }
            0x01 => continue, // standalone TEM
            0x00 | 0xd0..=0xd8 => return Err(Invalid),
            _ => {}
        }
        let len = word(input)?;
        let (segment, rest) = input.split_at_checked(len).ok_or(Invalid)?;
        let body = segment.get(2..).ok_or(Invalid)?;
        input = rest;
        match marker {
            0xc0..=0xc2 if frame.is_none() => frame = Some(Frame::new(body, marker == 0xc2)?),
            0xc0..=0xc2 => return Err(Invalid),
            // Arithmetic SOFs are a different coding process, not corrupt Huffman scans.
            0xc9..=0xcb | 0xcd..=0xcf => return Err(Error::UnsupportedFormat),
            0xc4 => tables.define(body)?,
            0xdd if body.len() == 2 => interval = word(body)?,
            0xdd => return Err(Invalid),
            0xda => frame
                .as_mut()
                .ok_or(Invalid)?
                .scan(body, &mut input, &tables, interval)?,
            _ => {} // The pixel decoder handles non-entropy segments (e.g. DQT).
        }
    }
}

fn word(input: &[u8]) -> Result<usize, Error> {
    Ok(u16::from_be_bytes(*input.first_chunk().ok_or(Invalid)?) as usize)
}

fn marker(input: &mut &[u8]) -> Result<u8, Error> {
    let mut rest = input.strip_prefix(&[0xff]).ok_or(Invalid)?;
    while let Some(after_fill) = rest.strip_prefix(&[0xff]) {
        rest = after_fill;
    }
    let (&marker, rest) = rest.split_first().ok_or(Invalid)?;
    *input = rest;
    Ok(marker)
}

struct Frame {
    width: u32,
    height: u32,
    progressive: bool,
    mcu_width: usize,
    mcu_height: usize,
    components: Vec<Component>,
}

struct Component {
    id: u8,
    h: usize,
    v: usize,
    blocks_wide: usize,
    blocks_high: usize,
    // Approximation bit position for each zigzag coefficient, or -1 before its first scan.
    approx: [i8; 64],
    nonzero: Vec<u64>,
}

impl Frame {
    fn new(body: &[u8], progressive: bool) -> Result<Self, Error> {
        let &[precision, h0, h1, w0, w1, count, ref entries @ ..] = body else {
            return Err(Invalid);
        };
        let (width, height) = (
            u16::from_be_bytes([w0, w1]).into(),
            u16::from_be_bytes([h0, h1]).into(),
        );
        check_dimensions(width, height)?;
        if precision != 8 || !(1..=4).contains(&count) || entries.len() != 3 * usize::from(count) {
            return Err(Invalid);
        }
        let mut components = Vec::<Component>::new();
        let (mut h_max, mut v_max) = (1, 1);
        for &[id, factors, _] in entries.as_chunks::<3>().0 {
            let (h, v) = (usize::from(factors >> 4), usize::from(factors & 15));
            if !(1..=4).contains(&h)
                || !(1..=4).contains(&v)
                || components.iter().any(|c| c.id == id)
            {
                return Err(Invalid);
            }
            h_max = h_max.max(h);
            v_max = v_max.max(v);
            components.push(Component {
                id,
                h,
                v,
                blocks_wide: 0,
                blocks_high: 0,
                approx: [-1; 64],
                nonzero: Vec::new(),
            });
        }
        for c in &mut components {
            c.blocks_wide = (width as usize * c.h).div_ceil(8 * h_max);
            c.blocks_high = (height as usize * c.v).div_ceil(8 * v_max);
        }
        Ok(Self {
            width,
            height,
            progressive,
            components,
            mcu_width: (width as usize).div_ceil(8 * h_max),
            mcu_height: (height as usize).div_ceil(8 * v_max),
        })
    }

    fn scan(
        &mut self,
        header: &[u8],
        input: &mut &[u8],
        tables: &Tables,
        interval: usize,
    ) -> Result<(), Error> {
        let (&count, header) = header.split_first().ok_or(Invalid)?;
        let count = usize::from(count);
        if !(1..=self.components.len()).contains(&count) || header.len() != 2 * count + 3 {
            return Err(Invalid);
        }
        let (selectors, spectral) = header.split_at(2 * count);
        let (start, end) = (usize::from(spectral[0]), usize::from(spectral[1]));
        let (high, low) = ((spectral[2] >> 4) as i8, (spectral[2] & 15) as i8);
        if self.progressive {
            if start > end
                || end >= 64
                || (start == 0 && end != 0)
                || (start != 0 && count != 1)
                || low > 13
                || (high != 0 && high != low + 1)
            {
                return Err(Invalid);
            }
        } else if (start, end, high, low) != (0, 63, 0, 0) {
            return Err(Invalid);
        }
        let scan = Scan {
            start,
            end,
            refine: high != 0,
            progressive: self.progressive,
        };
        let mut selected = Vec::with_capacity(count);
        for &[id, selector] in selectors.as_chunks::<2>().0 {
            let i = self
                .components
                .iter()
                .position(|c| c.id == id)
                .ok_or(Invalid)?;
            let c = &mut self.components[i];
            if self.progressive && start > 0 && c.approx[0] < 0 {
                return Err(Invalid);
            }
            let approx = &mut c.approx[start..=end];
            if approx
                .iter()
                .any(|&previous| previous != if high == 0 { -1 } else { high })
            {
                return Err(Invalid);
            }
            approx.fill(low);
            let (dc, ac) = (usize::from(selector >> 4), usize::from(selector & 15));
            let dc = tables.dc.get(dc).ok_or(Invalid)?.as_ref();
            let ac = tables.ac.get(ac).ok_or(Invalid)?.as_ref();
            selected.push((i, dc, ac));
        }

        let single = count == 1;
        let (cols, rows) = if single {
            let c = &mut self.components[selected[0].0];
            // Progressive AC scans are non-interleaved, with no padded edge blocks.
            // At most ceil(width/8)*ceil(height/8) words per component, and only
            // allocated when AC needs them (dimensions checked before allocation).
            if self.progressive && start > 0 && c.nonzero.is_empty() {
                c.nonzero.resize(c.blocks_wide * c.blocks_high, 0);
            }
            (c.blocks_wide, c.blocks_high)
        } else {
            (self.mcu_width, self.mcu_height)
        };
        let mut bits = Bits {
            input,
            byte: 0,
            left: 0,
        };
        let mut eob_run = 0;
        let mut restart = 0xd0;
        for mcu in 0..cols * rows {
            if interval != 0 && mcu != 0 && mcu % interval == 0 {
                bits.finish_interval(eob_run)?;
                if marker(&mut bits.input)? != restart {
                    return Err(Invalid);
                }
                restart = 0xd0 + ((restart - 0xd0 + 1) % 8);
            }
            for &(i, dc, ac) in &selected {
                let c = &mut self.components[i];
                let mut unused = 0;
                let nonzero = if self.progressive && start > 0 {
                    &mut c.nonzero[mcu]
                } else {
                    &mut unused
                };
                let blocks = if single { 1 } else { c.h * c.v };
                for _ in 0..blocks {
                    scan.block(&mut bits, dc, ac, nonzero, &mut eob_run)?;
                }
            }
        }
        bits.finish_interval(eob_run)?;
        *input = bits.input; // must now be at the very next marker, not extra data
        Ok(())
    }
}

#[derive(Default)]
struct Tables {
    dc: [Option<Huffman>; 4],
    ac: [Option<Huffman>; 4],
}

struct Huffman {
    // Canonical code range [first[len], first[len] + count[len]) for each length.
    lengths: [(u32, u32, usize); 16],
    symbols: Vec<u8>,
}

impl Tables {
    fn define(&mut self, mut body: &[u8]) -> Result<(), Error> {
        while !body.is_empty() {
            let (&selector, rest) = body.split_first().ok_or(Invalid)?;
            let counts = rest.first_chunk::<16>().ok_or(Invalid)?;
            let mut lengths = [(0, 0, 0); 16];
            let (mut first, mut offset) = (0, 0);
            for (i, &count) in counts.iter().enumerate() {
                let count = u32::from(count);
                lengths[i] = (first, count, offset);
                first += count;
                // JPEG leaves the all-ones code unassigned at each length (fill bits).
                if first >= (1 << (i + 1)) {
                    return Err(Invalid);
                }
                first <<= 1;
                offset += count as usize;
            }
            if offset == 0 || offset > 256 {
                return Err(Invalid);
            }
            let (symbols, rest) = rest[16..].split_at_checked(offset).ok_or(Invalid)?;
            let slot = match selector >> 4 {
                0 => self.dc.get_mut(usize::from(selector & 15)),
                1 => self.ac.get_mut(usize::from(selector & 15)),
                _ => None,
            }
            .ok_or(Invalid)?;
            *slot = Some(Huffman {
                lengths,
                symbols: symbols.to_vec(),
            });
            body = rest;
        }
        Ok(())
    }
}

impl Huffman {
    fn symbol(&self, bits: &mut Bits<'_>) -> Result<u8, Error> {
        let mut code = 0;
        for &(first, count, offset) in &self.lengths {
            code = (code << 1) | bits.take(1)?;
            if (first..first + count).contains(&code) {
                return Ok(self.symbols[offset + (code - first) as usize]);
            }
        }
        Err(Invalid)
    }
}

struct Bits<'a> {
    input: &'a [u8],
    byte: u8,
    left: u8,
}

impl Bits<'_> {
    fn take(&mut self, mut count: u8) -> Result<u32, Error> {
        let mut value = 0;
        while count != 0 {
            if self.left == 0 {
                let (&byte, rest) = self.input.split_first().ok_or(Invalid)?;
                // Only FF 00 represents an entropy octet. Never read through a marker.
                self.input = if byte == 0xff {
                    rest.strip_prefix(&[0]).ok_or(Invalid)?
                } else {
                    rest
                };
                self.byte = byte;
                self.left = 8;
            }
            let n = count.min(self.left);
            self.left -= n;
            count -= n;
            value = (value << n) | ((u32::from(self.byte) >> self.left) & ((1 << n) - 1));
        }
        Ok(value)
    }

    fn finish_interval(&mut self, eob_run: usize) -> Result<(), Error> {
        let mask = (1u32 << self.left) - 1;
        if eob_run != 0 || u32::from(self.byte) & mask != mask {
            return Err(Invalid);
        }
        self.left = 0;
        Ok(())
    }
}

struct Scan {
    start: usize,
    end: usize,
    refine: bool,
    progressive: bool,
}

impl Scan {
    fn block(
        &self,
        bits: &mut Bits<'_>,
        dc: Option<&Huffman>,
        ac: Option<&Huffman>,
        nonzero: &mut u64,
        eob: &mut usize,
    ) -> Result<(), Error> {
        if self.start == 0 {
            let size = if self.refine {
                1
            } else {
                dc.ok_or(Invalid)?.symbol(bits)?
            };
            if size > 11 {
                return Err(Invalid);
            }
            bits.take(size)?;
        }
        if self.end == 0 {
            return Ok(());
        }
        let ac = ac.ok_or(Invalid)?;
        let mut k = self.start.max(1);
        while *eob == 0 && k <= self.end {
            let symbol = ac.symbol(bits)?;
            let (run, size) = (usize::from(symbol >> 4), symbol & 15);
            if size == 0 && run != 15 {
                if self.progressive {
                    *eob = (1 << run) + bits.take(run as u8)? as usize;
                } else if run != 0 {
                    return Err(Invalid);
                }
                break;
            }
            if self.refine {
                // New nonzero coefficient: sign bit comes before corrections to
                // existing nonzeros. The run counts only *zero* coefficients.
                if size > 1 {
                    return Err(Invalid);
                }
                bits.take(size)?;
                let mut zeros = run;
                loop {
                    if k > self.end {
                        return Err(Invalid);
                    }
                    if *nonzero & (1 << k) != 0 {
                        bits.take(1)?;
                    } else if zeros == 0 {
                        if size == 1 {
                            *nonzero |= 1 << k;
                        }
                        k += 1;
                        break;
                    } else {
                        zeros -= 1;
                    }
                    k += 1;
                }
            } else {
                // ZRL skips exactly 16 coefficients; any nonzero is at k + run.
                k += run;
                if k > self.end || size > 10 {
                    return Err(Invalid);
                }
                bits.take(size)?;
                if self.progressive && size != 0 {
                    *nonzero |= 1 << k;
                }
                k += 1;
            }
        }
        if *eob != 0 {
            if self.refine && k <= self.end {
                let band = (u64::MAX >> (63 - self.end)) & (u64::MAX << k);
                bits.take((*nonzero & band).count_ones() as u8)?;
            }
            *eob -= 1;
        }
        Ok(())
    }
}
