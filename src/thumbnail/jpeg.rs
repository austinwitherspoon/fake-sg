//! Write source-compatible baseline JPEG thumbnails from resized Q16 pixels.
//!
//! The encoder mirrors the source server's libjpeg Q16 settings: IFAST
//! forward DCT, quality 90, optimized Huffman tables, and the source JPEG's
//! chroma sampling factors. Keeping the small baseline encoder here avoids
//! relying on encoder defaults that vary between libraries.

use super::Image;

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

const LUMA_QUANT: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];

const CHROMA_QUANT: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const AAN_SCALE: [i32; 64] = [
    16384, 22725, 21407, 19266, 16384, 12873, 8867, 4520, 22725, 31521, 29692, 26722, 22725, 17855,
    12299, 6270, 21407, 29692, 27969, 25172, 21407, 16819, 11585, 5906, 19266, 26722, 25172, 22654,
    19266, 15137, 10426, 5315, 16384, 22725, 21407, 19266, 16384, 12873, 8867, 4520, 12873, 17855,
    16819, 15137, 12873, 10114, 6967, 3552, 8867, 12299, 11585, 10426, 8867, 6967, 4799, 2446,
    4520, 6270, 5906, 5315, 4520, 3552, 2446, 1247,
];

#[derive(Clone)]
struct Component {
    h: usize,
    v: usize,
    table: usize,
    blocks_wide: usize,
    blocks_high: usize,
    blocks: Vec<[i16; 64]>,
}

#[derive(Clone)]
struct HuffmanTable {
    counts: [u8; 16],
    values: Vec<u8>,
    codes: [u16; 256],
    sizes: [u8; 256],
}

/// Encode a resized image with libjpeg's baseline quality-90 thumbnail settings.
///
/// `sampling` contains the source JPEG's horizontal and vertical sampling
/// factors. Empty sampling uses 4:4:4 for non-JPEG sources.
pub(super) fn encode(image: &Image, sampling: &[(u8, u8)]) -> Vec<u8> {
    let gray = is_gray(image);
    let components = if gray { 1 } else { 3 };
    let factors = component_sampling(components, sampling);
    let (quant_luma, quant_chroma) = quant_tables();
    let mut image_components = make_components(image, gray, &factors, &quant_luma, &quant_chroma);
    let tables = make_huffman_tables(&image_components, components);
    let mut output = Vec::new();
    output.extend_from_slice(&[0xff, 0xd8]);
    write_app0(&mut output);
    write_dqt(&mut output, 0, &quant_luma);
    if components == 3 {
        write_dqt(&mut output, 1, &quant_chroma);
    }
    write_sof(&mut output, image, &image_components, components);
    write_dht(&mut output, &tables, components);
    write_sos(&mut output, components);
    encode_scan(&mut output, &mut image_components, &tables, components);
    output.extend_from_slice(&[0xff, 0xd9]);
    output
}

/// Tell whether every Q16 pixel has equal red, green, and blue channels.
fn is_gray(image: &Image) -> bool {
    image.channels == 1
        || image
            .color
            .chunks_exact(image.channels)
            .all(|pixel| pixel[0] == pixel[1] && pixel[1] == pixel[2])
}

/// Pick component factors, retaining valid JPEG sampling and using 4:4:4 otherwise.
fn component_sampling(components: usize, source: &[(u8, u8)]) -> Vec<(usize, usize)> {
    if components == 1 {
        return vec![
            source
                .first()
                .map(|(h, v)| (usize::from(*h), usize::from(*v)))
                .filter(|(h, v)| *h > 0 && *v > 0 && *h <= 4 && *v <= 4)
                .unwrap_or((1, 1)),
        ];
    }
    if source.len() >= 3
        && source[..3]
            .iter()
            .all(|(h, v)| *h > 0 && *v > 0 && *h <= 4 && *v <= 4)
        && source[1..3]
            .iter()
            .all(|(h, v)| *h <= source[0].0 && *v <= source[0].1)
    {
        source[..3]
            .iter()
            .map(|(h, v)| (usize::from(*h), usize::from(*v)))
            .collect()
    } else {
        vec![(1, 1); 3]
    }
}

/// Scale the Annex K quantization tables for quality 90.
fn quant_tables() -> ([u8; 64], [u8; 64]) {
    let scale = 20u16;
    let scale_table = |base: &[u8; 64]| {
        let mut output = [0; 64];
        for (out, value) in output.iter_mut().zip(base) {
            *out = (((u16::from(*value) * scale + 50) / 100).clamp(1, 255)) as u8;
        }
        output
    };
    (scale_table(&LUMA_QUANT), scale_table(&CHROMA_QUANT))
}

/// Convert each pixel to the 8-bit input samples used by libjpeg.
fn samples(image: &Image, gray: bool) -> Vec<Vec<u8>> {
    let to_8 = |sample: u16| {
        let value = u32::from(sample) + 128;
        ((value - (value >> 8)) >> 8) as i32
    };
    if gray {
        return vec![
            image
                .color
                .chunks_exact(image.channels)
                .map(|pixel| to_8(pixel[0]).clamp(0, 255) as u8)
                .collect(),
        ];
    }
    let mut output = (0..3)
        .map(|_| Vec::with_capacity(image.width * image.height))
        .collect::<Vec<_>>();
    for pixel in image.color.chunks_exact(image.channels) {
        let r = to_8(pixel[0]);
        let g = to_8(pixel[1]);
        let b = to_8(pixel[2]);
        output[0].push(((19595 * r + 38470 * g + 7471 * b + 32768) >> 16).clamp(0, 255) as u8);
        output[1].push(
            ((-11059 * r - 21709 * g + 32768 * b + (128 << 16) + 32767) >> 16).clamp(0, 255) as u8,
        );
        output[2].push(
            ((32768 * r - 27439 * g - 5329 * b + (128 << 16) + 32767) >> 16).clamp(0, 255) as u8,
        );
    }
    output
}

/// Convert the padded image into component blocks and quantize each block.
fn make_components(
    image: &Image,
    gray: bool,
    factors: &[(usize, usize)],
    quant_luma: &[u8; 64],
    quant_chroma: &[u8; 64],
) -> Vec<Component> {
    let source = samples(image, gray);
    let max_h = factors.iter().map(|(h, _)| *h).max().unwrap_or(1);
    let max_v = factors.iter().map(|(_, v)| *v).max().unwrap_or(1);
    let mcu_wide = image.width.div_ceil(max_h * 8);
    let mcu_high = image.height.div_ceil(max_v * 8);
    let padded_width = mcu_wide * max_h * 8;
    let padded_height = mcu_high * max_v * 8;
    factors
        .iter()
        .enumerate()
        .map(|(index, (h, v))| {
            let plane = &source[index];
            let mut padded = vec![0u8; padded_width * padded_height];
            for y in 0..padded_height {
                let source_y = y.min(image.height - 1);
                for x in 0..padded_width {
                    let source_x = x.min(image.width - 1);
                    padded[y * padded_width + x] = plane[source_y * image.width + source_x];
                }
            }
            let component_width = padded_width * h / max_h;
            let component_height = padded_height * v / max_v;
            let downsampled = downsample(
                &padded,
                padded_width,
                component_width,
                component_height,
                max_h / h,
                max_v / v,
            );
            let blocks_wide = component_width / 8;
            let blocks_high = component_height / 8;
            let actual_wide = (image.width * h).div_ceil(max_h * 8);
            let actual_high = (image.height * v).div_ceil(max_v * 8);
            let quant = if index == 0 { quant_luma } else { quant_chroma };
            let table = if index == 0 { 0 } else { 1 };
            let mut blocks: Vec<[i16; 64]> = Vec::with_capacity(blocks_wide * blocks_high);
            for by in 0..blocks_high {
                for bx in 0..blocks_wide {
                    if bx >= actual_wide || by >= actual_high {
                        let source_index = by.min(actual_high.saturating_sub(1)) * blocks_wide
                            + bx.min(actual_wide.saturating_sub(1));
                        let mut dummy = [0i16; 64];
                        if let Some(block) = blocks.get(source_index) {
                            dummy[0] = block[0];
                        }
                        blocks.push(dummy);
                        continue;
                    }
                    let mut block = [0i32; 64];
                    for y in 0..8 {
                        for x in 0..8 {
                            block[y * 8 + x] =
                                i32::from(downsampled[(by * 8 + y) * component_width + bx * 8 + x])
                                    - 128;
                        }
                    }
                    fdct(&mut block);
                    let mut quantized = [0i16; 64];
                    for (i, coefficient) in block.iter().enumerate() {
                        let divisor = (i32::from(quant[i]) * AAN_SCALE[i] + 1024) >> 11;
                        quantized[i] = rounded_division(*coefficient, divisor) as i16;
                    }
                    blocks.push(quantized);
                }
            }
            Component {
                h: *h,
                v: *v,
                table,
                blocks_wide,
                blocks_high,
                blocks,
            }
        })
        .collect()
}

/// Downsample padded rows and columns using libjpeg's common sampler kernels.
fn downsample(
    input: &[u8],
    input_width: usize,
    output_width: usize,
    output_height: usize,
    h_expand: usize,
    v_expand: usize,
) -> Vec<u8> {
    let mut output = vec![0; output_width * output_height];
    for y in 0..output_height {
        for x in 0..output_width {
            let mut sum = 0usize;
            for dy in 0..v_expand {
                for dx in 0..h_expand {
                    sum +=
                        usize::from(input[(y * v_expand + dy) * input_width + x * h_expand + dx]);
                }
            }
            let divisor = h_expand * v_expand;
            let bias = match (h_expand, v_expand) {
                (2, 1) => x & 1,
                (2, 2) => 1 + (x & 1),
                _ => divisor / 2,
            };
            output[y * output_width + x] = ((sum + bias) / divisor).min(255) as u8;
        }
    }
    output
}

/// Apply libjpeg's two-pass IFAST forward DCT in place.
fn fdct(block: &mut [i32; 64]) {
    for row in 0..8 {
        let mut values = [0i32; 8];
        values.copy_from_slice(&block[row * 8..row * 8 + 8]);
        fdct_1d(&mut values);
        block[row * 8..row * 8 + 8].copy_from_slice(&values);
    }
    for col in 0..8 {
        let mut values = [0i32; 8];
        for row in 0..8 {
            values[row] = block[row * 8 + col];
        }
        fdct_1d(&mut values);
        for row in 0..8 {
            block[row * 8 + col] = values[row];
        }
    }
}

/// Apply one dimension of the scaled integer DCT using libjpeg's constants.
fn fdct_1d(data: &mut [i32; 8]) {
    let tmp0 = data[0] + data[7];
    let tmp7 = data[0] - data[7];
    let tmp1 = data[1] + data[6];
    let tmp6 = data[1] - data[6];
    let tmp2 = data[2] + data[5];
    let tmp5 = data[2] - data[5];
    let tmp3 = data[3] + data[4];
    let tmp4 = data[3] - data[4];

    let tmp10 = tmp0 + tmp3;
    let tmp13 = tmp0 - tmp3;
    let tmp11 = tmp1 + tmp2;
    let tmp12 = tmp1 - tmp2;

    data[0] = tmp10 + tmp11;
    data[4] = tmp10 - tmp11;
    let z1 = ((tmp12 + tmp13) * 181) >> 8;
    data[2] = tmp13 + z1;
    data[6] = tmp13 - z1;

    let tmp0 = tmp4 + tmp5;
    let tmp1 = tmp5 + tmp6;
    let tmp2 = tmp6 + tmp7;
    let z5 = ((tmp0 - tmp2) * 98) >> 8;
    let z2 = ((tmp0 * 139) >> 8) + z5;
    let z4 = ((tmp2 * 334) >> 8) + z5;
    let z3 = (tmp1 * 181) >> 8;
    let z11 = tmp7 + z3;
    let z13 = tmp7 - z3;
    data[5] = z13 + z2;
    data[3] = z13 - z2;
    data[1] = z11 + z4;
    data[7] = z11 - z4;
}

/// Round a signed coefficient as libjpeg's integer quantizer does.
fn rounded_division(value: i32, divisor: i32) -> i32 {
    if value < 0 {
        -((-value + divisor / 2) / divisor)
    } else {
        (value + divisor / 2) / divisor
    }
}

/// Count the DC and AC symbols needed by each component's Huffman table.
fn make_huffman_tables(components: &[Component], count: usize) -> [HuffmanTable; 4] {
    let mut frequencies = [[0u32; 256]; 4];
    let mut previous_dc = [0i32; 3];
    for (component_index, table, coefficients) in scan_blocks(components, count) {
        let dc = i32::from(coefficients[0]);
        let difference = dc - previous_dc[component_index];
        previous_dc[component_index] = dc;
        frequencies[table][category(difference) as usize] += 1;
        let mut run = 0usize;
        for index in ZIGZAG.iter().skip(1) {
            let value = i32::from(coefficients[*index]);
            if value == 0 {
                run += 1;
            } else {
                while run >= 16 {
                    frequencies[2 + table][0xf0] += 1;
                    run -= 16;
                }
                let symbol = (run << 4) | category(value) as usize;
                frequencies[2 + table][symbol] += 1;
                run = 0;
            }
        }
        if run > 0 {
            frequencies[2 + table][0] += 1;
        }
    }
    std::array::from_fn(|index| {
        if count == 1 && matches!(index, 1 | 3) {
            HuffmanTable {
                counts: [0; 16],
                values: Vec::new(),
                codes: [0; 256],
                sizes: [0; 256],
            }
        } else {
            build_huffman(&frequencies[index])
        }
    })
}

/// Visit blocks in JPEG scan order with their selected Huffman table.
fn scan_blocks(components: &[Component], count: usize) -> Vec<(usize, usize, &[i16; 64])> {
    let mut blocks = Vec::new();
    if count == 1 {
        let component = &components[0];
        for block in &component.blocks {
            blocks.push((0, component.table, block));
        }
    } else {
        let mcus_wide = components[0].blocks_wide / components[0].h;
        let mcus_high = components[0].blocks_high / components[0].v;
        for my in 0..mcus_high {
            for mx in 0..mcus_wide {
                for (component_index, component) in components.iter().enumerate() {
                    for y in 0..component.v {
                        for x in 0..component.h {
                            let index = (my * component.v + y) * component.blocks_wide
                                + mx * component.h
                                + x;
                            blocks.push((
                                component_index,
                                component.table,
                                &component.blocks[index],
                            ));
                        }
                    }
                }
            }
        }
    }
    blocks
}

/// Return the number of magnitude bits used by a nonzero coefficient.
fn category(value: i32) -> u8 {
    if value == 0 {
        0
    } else {
        (32 - value.unsigned_abs().leading_zeros()) as u8
    }
}

/// Build an optimized canonical Huffman table with JPEG's 16-bit length limit.
fn build_huffman(frequency: &[u32; 256]) -> HuffmanTable {
    let mut freq = [0u64; 257];
    let mut links = [-1i16; 257];
    let mut sizes = [0u8; 257];
    for (index, value) in frequency.iter().enumerate() {
        freq[index] = u64::from(*value);
    }
    freq[256] = 1;
    loop {
        let mut first = None;
        let mut second = None;
        for index in 0..=256 {
            if freq[index] == 0 {
                continue;
            }
            if first.is_none_or(|old| freq[index] <= freq[old]) {
                second = first;
                first = Some(index);
            } else if second.is_none_or(|old| freq[index] <= freq[old]) {
                second = Some(index);
            }
        }
        let (Some(first), Some(second)) = (first, second) else {
            break;
        };
        freq[first] += freq[second];
        freq[second] = 0;
        sizes[first] += 1;
        let mut node = first;
        while links[node] >= 0 {
            node = links[node] as usize;
            sizes[node] += 1;
        }
        links[node] = second as i16;
        sizes[second] += 1;
        let mut node = second;
        while links[node] >= 0 {
            node = links[node] as usize;
            sizes[node] += 1;
        }
    }
    let mut bits = [0i32; 33];
    for size in sizes {
        if size > 0 {
            bits[usize::from(size)] += 1;
        }
    }
    for length in (17..=32).rev() {
        while bits[length] > 0 {
            let mut shorter = length - 2;
            while bits[shorter] == 0 {
                shorter -= 1;
            }
            bits[length] -= 2;
            bits[length - 1] += 1;
            bits[shorter + 1] += 2;
            bits[shorter] -= 1;
        }
    }
    let mut length = 16;
    while bits[length] == 0 {
        length -= 1;
    }
    bits[length] -= 1;

    let mut symbols: Vec<(usize, u8)> = (0..256)
        .filter(|index| frequency[*index] > 0)
        .map(|index| (index, sizes[index]))
        .collect();
    symbols.sort_by_key(|(_, size)| *size);
    debug_assert_eq!(
        bits[1..17].iter().sum::<i32>(),
        symbols.len() as i32,
        "length-limited Huffman table lost or added a symbol",
    );
    let mut counts = [0u8; 16];
    let mut values = Vec::with_capacity(symbols.len());
    let mut at = 0;
    for code_length in 1..=16 {
        let count = bits[code_length].max(0) as usize;
        counts[code_length - 1] = count as u8;
        for _ in 0..count {
            if let Some((symbol, _)) = symbols.get(at) {
                values.push(*symbol as u8);
                at += 1;
            }
        }
    }
    let mut codes = [0u16; 256];
    let mut code_sizes = [0u8; 256];
    let mut code = 0u16;
    let mut index = 0usize;
    for size in 1..=16 {
        for _ in 0..counts[size - 1] {
            if let Some(symbol) = values.get(index) {
                codes[usize::from(*symbol)] = code;
                code_sizes[usize::from(*symbol)] = size as u8;
            }
            code += 1;
            index += 1;
        }
        code <<= 1;
    }
    debug_assert!(symbols.iter().all(|(symbol, _)| code_sizes[*symbol] > 0));
    HuffmanTable {
        counts,
        values,
        codes,
        sizes: code_sizes,
    }
}

/// Emit the JPEG SOI and minimal JFIF 1.01 APP0 segment.
fn write_app0(output: &mut Vec<u8>) {
    output.extend_from_slice(&[
        0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0, 1, 1, 0, 0, 1, 0, 1, 0, 0,
    ]);
}

/// Write one baseline quantization table in zigzag order.
fn write_dqt(output: &mut Vec<u8>, id: u8, table: &[u8; 64]) {
    output.extend_from_slice(&[0xff, 0xdb, 0, 67, id]);
    for index in ZIGZAG {
        output.push(table[index]);
    }
}

/// Write the baseline frame header and each component's sampling factors.
fn write_sof(output: &mut Vec<u8>, image: &Image, components: &[Component], count: usize) {
    let length = 8 + 3 * count;
    output.extend_from_slice(&[0xff, 0xc0]);
    output.extend_from_slice(&(length as u16).to_be_bytes());
    output.push(8);
    output.extend_from_slice(&(image.height as u16).to_be_bytes());
    output.extend_from_slice(&(image.width as u16).to_be_bytes());
    output.push(count as u8);
    for (index, component) in components.iter().enumerate() {
        output.push(index as u8 + 1);
        output.push(((component.h as u8) << 4) | component.v as u8);
        output.push(component.table as u8);
    }
}

/// Write the optimized DC and AC tables in libjpeg's observed marker order.
fn write_dht(output: &mut Vec<u8>, tables: &[HuffmanTable; 4], components: usize) {
    let indices: &[usize] = if components == 1 {
        &[0, 2]
    } else {
        &[0, 2, 1, 3]
    };
    for index in indices {
        let table = &tables[*index];
        let length = 1 + 16 + table.values.len() + 2;
        output.extend_from_slice(&[0xff, 0xc4]);
        output.extend_from_slice(&(length as u16).to_be_bytes());
        output.push(if *index < 2 {
            *index as u8
        } else {
            0x10 | (*index as u8 - 2)
        });
        output.extend_from_slice(&table.counts);
        output.extend_from_slice(&table.values);
    }
}

/// Write a sequential baseline scan header.
fn write_sos(output: &mut Vec<u8>, components: usize) {
    output.extend_from_slice(&[0xff, 0xda]);
    output.extend_from_slice(&((6 + 2 * components) as u16).to_be_bytes());
    output.push(components as u8);
    for index in 0..components {
        let table = if index == 0 { 0 } else { 1 };
        output.push(index as u8 + 1);
        output.push((table << 4) | table);
    }
    output.extend_from_slice(&[0, 63, 0]);
}

/// Encode blocks with differential DC values and run-length-coded AC values.
fn encode_scan(
    output: &mut Vec<u8>,
    components: &mut [Component],
    tables: &[HuffmanTable; 4],
    count: usize,
) {
    let blocks = scan_blocks(components, count);
    let mut writer = BitWriter::default();
    let mut previous_dc = [0i32; 3];
    for (component_index, table, block) in blocks {
        let dc = i32::from(block[0]);
        let difference = dc - previous_dc[component_index];
        previous_dc[component_index] = dc;
        let size = category(difference);
        writer.huffman(&tables[table], size);
        if size > 0 {
            writer.bits(amplitude(difference, size), size);
        }
        let mut run = 0usize;
        for index in ZIGZAG.iter().skip(1) {
            let value = i32::from(block[*index]);
            if value == 0 {
                run += 1;
            } else {
                while run >= 16 {
                    writer.huffman(&tables[2 + table], 0xf0);
                    run -= 16;
                }
                let size = category(value);
                writer.huffman(&tables[2 + table], ((run << 4) | usize::from(size)) as u8);
                writer.bits(amplitude(value, size), size);
                run = 0;
            }
        }
        if run > 0 {
            writer.huffman(&tables[2 + table], 0);
        }
    }
    writer.finish(output);
}

/// Encode a signed coefficient in JPEG's additional-bits representation.
fn amplitude(value: i32, size: u8) -> u16 {
    if value >= 0 {
        value as u16
    } else {
        (value + ((1i32 << size) - 1)) as u16
    }
}

#[derive(Default)]
struct BitWriter {
    buffer: u32,
    count: u8,
    pending: Vec<u8>,
}

impl BitWriter {
    /// Append the requested most-significant bits to the entropy stream.
    fn bits(&mut self, value: u16, count: u8) {
        if count == 0 {
            return;
        }
        self.buffer = (self.buffer << count) | u32::from(value & ((1u16 << count) - 1));
        self.count += count;
        while self.count >= 8 {
            self.count -= 8;
            self.byte((self.buffer >> self.count) as u8);
            self.buffer &= (1u32 << self.count) - 1;
        }
    }

    /// Append a symbol using its canonical Huffman code.
    fn huffman(&mut self, table: &HuffmanTable, symbol: u8) {
        let size = table.sizes[usize::from(symbol)];
        self.bits(table.codes[usize::from(symbol)], size);
    }

    /// Write one entropy byte and stuff a zero after every `0xff`.
    fn byte(&mut self, value: u8) {
        self.pending.push(value);
        if value == 0xff {
            self.pending.push(0);
        }
    }

    /// Pad the last entropy byte with one bits and append it to the output.
    fn finish(mut self, output: &mut Vec<u8>) {
        if self.count > 0 {
            let fill = 8 - self.count;
            let value = ((self.buffer << fill) | ((1u32 << fill) - 1)) as u8;
            self.byte(value);
        }
        output.extend_from_slice(&self.pending);
    }
}

#[cfg(test)]
mod tests {
    //! Check JPEG quality tables, DCT output, and a complete solid-color file.

    use super::*;

    /// Keep a solid image's encoded file valid and repeatable.
    #[test]
    fn solid_color_encodes_as_baseline_jpeg() {
        let image = Image {
            width: 232,
            height: 232,
            channels: 3,
            color: [200 * 257, 100 * 257, 50 * 257].repeat(232 * 232),
            alpha: None,
        };
        let factors = [(1, 1); 3];
        let (luma, chroma) = quant_tables();
        let components = make_components(&image, false, &factors, &luma, &chroma);
        assert!(components.iter().all(|component| {
            component
                .blocks
                .iter()
                .all(|block| block[1..].iter().all(|v| *v == 0))
        }));
        let bytes = encode(&image, &[]);
        assert_eq!(&bytes[..4], b"\xff\xd8\xff\xe0");
        assert_eq!(&bytes[bytes.len() - 2..], b"\xff\xd9");
        let decoded = mozjpeg::Decompress::new_mem(&bytes).unwrap();
        assert_eq!(decoded.size(), (232, 232));
    }

    /// Round signed DCT coefficients symmetrically around zero.
    #[test]
    fn rounds_quantization_coefficients() {
        assert_eq!(rounded_division(5, 4), 1);
        assert_eq!(rounded_division(6, 4), 2);
        assert_eq!(rounded_division(-5, 4), -1);
        assert_eq!(rounded_division(-6, 4), -2);
    }
}
