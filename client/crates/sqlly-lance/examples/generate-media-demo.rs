#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::{
    FixedSizeListArray, Float32Array, Int32Array, RecordBatch, RecordBatchIterator, StringArray,
};
use arrow_schema::{DataType, Field, Schema};
use futures::TryStreamExt;
use serde::Serialize;
use sqlly_lance::media::{inspect_bytes, read_scoped_image};
use sqlly_lance::{DistanceMetric, LanceAdapter, SearchExecution, SearchMode, SearchRequest};

const GENERATOR_ID: &str = "generate-media-demo";
const DEFAULT_ITEMS: usize = 256;
const MIN_ITEMS: usize = 32;
const MAX_ITEMS: usize = 1_024;
const WIDTH: u32 = 64;
const HEIGHT: u32 = 64;
const DIMENSIONS: usize = 16;
const MODEL_ID: &str = "synthetic-pixel-stats-v1";
const EXACT_DUPLICATE_SOURCE: usize = 1;
const EXACT_DUPLICATE: usize = 2;
const NEAR_DUPLICATE_SOURCE: usize = 3;
const NEAR_DUPLICATE: usize = 4;
const MISLABELED: usize = 5;
const CORRUPT: usize = 6;
const CATEGORIES: [&str; 4] = ["mug", "bottle", "lamp", "speaker"];
const COLORS: [(&str, [u8; 3]); 8] = [
    ("red", [218, 74, 64]),
    ("orange", [230, 139, 55]),
    ("yellow", [224, 190, 62]),
    ("green", [75, 154, 103]),
    ("cyan", [64, 157, 174]),
    ("blue", [72, 105, 190]),
    ("purple", [139, 96, 171]),
    ("pink", [202, 111, 145]),
];

#[derive(Clone)]
struct Item {
    id: String,
    category: &'static str,
    color: &'static str,
    description: String,
    label: &'static str,
    sha256: String,
    vector: Vec<f32>,
    source_path: String,
    source_kind: &'static str,
    media_status: &'static str,
    width: Option<u32>,
    height: Option<u32>,
    exact_duplicate_of: Option<String>,
    near_duplicate_of: Option<String>,
    bytes: Vec<u8>,
    pixels: Vec<u8>,
}

struct Arguments {
    output: PathBuf,
    overwrite: bool,
    items: usize,
}

#[derive(Serialize)]
struct Manifest {
    schema_version: u32,
    generator: &'static str,
    dataset: &'static str,
    synthetic: bool,
    original_artwork: bool,
    network_fetches: bool,
    description: &'static str,
    table: &'static str,
    item_count: usize,
    valid_image_count: usize,
    corrupt_image_count: usize,
    image_format: ImageFormat,
    approved_media_root: ApprovedMediaRoot,
    artificial_vectors: ArtificialVectors,
    selectivity: Selectivity,
    exact_duplicate_groups: Vec<ExactDuplicateGroup>,
    seeded_near_duplicates: Vec<NearDuplicate>,
    mislabeled_items: Vec<MislabeledItem>,
    corrupt_images: Vec<CorruptImage>,
    measured_exact_searches: Vec<SimilarityProbe>,
    table_version: u64,
}

#[derive(Serialize)]
struct ImageFormat {
    format: &'static str,
    width: u32,
    height: u32,
    encoding: &'static str,
}

#[derive(Serialize)]
struct ApprovedMediaRoot {
    root: &'static str,
    resolution: &'static str,
    source_path_style: &'static str,
}

#[derive(Serialize)]
struct ArtificialVectors {
    model_id: &'static str,
    dimensions: usize,
    artificial: bool,
    semantic_quality_benchmark: bool,
    construction: &'static str,
}

#[derive(Serialize)]
struct Selectivity {
    categories: BTreeMap<&'static str, usize>,
    colors: BTreeMap<&'static str, usize>,
    labels: BTreeMap<&'static str, usize>,
    media_status: BTreeMap<&'static str, usize>,
}

#[derive(Serialize)]
struct ExactDuplicateGroup {
    sha256: String,
    byte_length: usize,
    item_ids: Vec<String>,
    relative_paths: Vec<String>,
}

#[derive(Serialize)]
struct NearDuplicate {
    source_item_id: String,
    candidate_item_id: String,
    source_sha256: String,
    candidate_sha256: String,
    hashes_match: bool,
    changed_pixel: [u32; 2],
    changed_channel: &'static str,
    artificial_l2_distance: f32,
    relationship: &'static str,
}

#[derive(Serialize)]
struct MislabeledItem {
    item_id: String,
    relative_path: String,
    stored_label: &'static str,
    visual_category: &'static str,
    expected_label: &'static str,
}

#[derive(Serialize)]
struct CorruptImage {
    item_id: String,
    relative_path: String,
    sha256: String,
    byte_length: usize,
    fault: &'static str,
    inspection_error: String,
}

#[derive(Serialize)]
struct SimilarityProbe {
    query_id: &'static str,
    query_item_id: String,
    query_vector: Vec<f32>,
    k: usize,
    metric: &'static str,
    search_mode: SearchMode,
    execution: SearchExecution,
    artificial_vectors: bool,
    hits: Vec<SimilarityHit>,
}

#[derive(Serialize)]
struct SimilarityHit {
    rank: usize,
    item_id: String,
    distance: f32,
    sha256: String,
    relative_path: String,
    classification: &'static str,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let Some(arguments) = parse_arguments(std::env::args().skip(1))? else {
        println!("{}", usage());
        return Ok(());
    };
    prepare_output(&arguments.output, arguments.overwrite)?;
    let manifest = generate(&arguments.output, arguments.items).await?;
    write_json(&arguments.output.join("manifest.json"), &manifest)?;
    println!(
        "Generated Dataset B with {} original synthetic product items at {}",
        manifest.item_count,
        arguments.output.display()
    );
    println!(
        "Raw dataset: {}",
        arguments.output.join("products.lance").display()
    );
    println!(
        "Approved media root: {}; exact duplicate groups: {}; corrupt images: {}",
        arguments.output.display(),
        manifest.exact_duplicate_groups.len(),
        manifest.corrupt_images.len()
    );
    Ok(())
}

async fn generate(output: &Path, count: usize) -> Result<Manifest, Box<dyn std::error::Error>> {
    let images = output.join("images");
    fs::create_dir(&images)?;
    let items = items(count)?;
    for item in &items {
        let relative = Path::new(&item.source_path);
        if relative.is_absolute() || relative.components().count() != 2 {
            return Err(format!("unsafe generated media path {}", item.source_path).into());
        }
        fs::write(output.join(relative), &item.bytes)?;
    }

    let mut inspected_items = Vec::with_capacity(items.len());
    let mut corrupt_images = Vec::new();
    for item in items {
        let bytes = fs::read(output.join(&item.source_path))?;
        if bytes != item.bytes || sha256_hex(&bytes) != item.sha256 {
            return Err(format!("written bytes differ for {}", item.id).into());
        }
        match inspect_bytes(&bytes) {
            Ok(descriptor) => {
                if item.media_status != "ok"
                    || descriptor
                        .dimensions
                        .map(|dimensions| (dimensions.width, dimensions.height))
                        != Some((WIDTH, HEIGHT))
                {
                    return Err(format!("unexpected valid image status for {}", item.id).into());
                }
                let scoped = read_scoped_image(
                    output,
                    Path::new(&item.source_path),
                    sqlly_lance::media::DEFAULT_MEDIA_BYTE_LIMIT,
                )?;
                if scoped != bytes {
                    return Err(format!("approved-root read differs for {}", item.id).into());
                }
            }
            Err(error) => {
                if item.media_status != "corrupt_truncated" {
                    return Err(format!("unexpected corrupt image {}: {error}", item.id).into());
                }
                corrupt_images.push(CorruptImage {
                    item_id: item.id.clone(),
                    relative_path: item.source_path.clone(),
                    sha256: item.sha256.clone(),
                    byte_length: bytes.len(),
                    fault: "PNG is truncated before the complete IHDR header; no decoder or network fetch is attempted.",
                    inspection_error: error.to_string(),
                });
            }
        }
        inspected_items.push(item);
    }
    let items = inspected_items;
    let connection = lancedb::connect(path(output)?).execute().await?;
    let table = connection
        .create_table("products", reader(batch(&items)?))
        .execute()
        .await?;
    let table_version = table.version().await?;
    drop(table);
    let adapter = LanceAdapter::open_embedded(output).await?;
    let exact_duplicate_groups = exact_duplicate_groups(&items);
    if !exact_duplicate_groups.iter().any(|group| {
        group.item_ids
            == [
                items[EXACT_DUPLICATE_SOURCE].id.clone(),
                items[EXACT_DUPLICATE].id.clone(),
            ]
    }) {
        return Err("the controlled exact duplicate pair was not measured from file hashes".into());
    }
    let near_duplicates = vec![NearDuplicate {
        source_item_id: items[NEAR_DUPLICATE_SOURCE].id.clone(),
        candidate_item_id: items[NEAR_DUPLICATE].id.clone(),
        source_sha256: items[NEAR_DUPLICATE_SOURCE].sha256.clone(),
        candidate_sha256: items[NEAR_DUPLICATE].sha256.clone(),
        hashes_match: items[NEAR_DUPLICATE_SOURCE].sha256 == items[NEAR_DUPLICATE].sha256,
        changed_pixel: [10, 10],
        changed_channel: "red",
        artificial_l2_distance: l2_distance(
            &items[NEAR_DUPLICATE_SOURCE].vector,
            &items[NEAR_DUPLICATE].vector,
        ),
        relationship: "seeded_near_duplicate_not_byte_exact",
    }];
    if near_duplicates[0].hashes_match || near_duplicates[0].artificial_l2_distance <= 0.0 {
        return Err("the controlled near duplicate is not distinct".into());
    }
    let mut measured_exact_searches = Vec::new();
    for (query_id, index) in [
        ("exact-duplicate-probe", EXACT_DUPLICATE_SOURCE),
        ("near-duplicate-probe", NEAR_DUPLICATE_SOURCE),
        ("mislabel-probe", MISLABELED),
    ] {
        measured_exact_searches.push(similarity_probe(&adapter, query_id, index, &items).await?);
    }
    validate_probes(&measured_exact_searches, &items)?;
    let selectivity = selectivity(&items);
    Ok(Manifest {
        schema_version: 1,
        generator: GENERATOR_ID,
        dataset: "B",
        synthetic: true,
        original_artwork: true,
        network_fetches: false,
        description: "Original geometric product PNGs with measured byte hashes and exact-search distances; artificial vectors are not embeddings from a model.",
        table: "products",
        item_count: items.len(),
        valid_image_count: items
            .iter()
            .filter(|item| item.media_status == "ok")
            .count(),
        corrupt_image_count: corrupt_images.len(),
        image_format: ImageFormat {
            format: "PNG",
            width: WIDTH,
            height: HEIGHT,
            encoding: "8-bit RGB, non-interlaced, uncompressed DEFLATE stored blocks with valid CRC-32 and Adler-32 checksums",
        },
        approved_media_root: ApprovedMediaRoot {
            root: ".",
            resolution: "Resolve the generated directory containing manifest.json as the approved media root.",
            source_path_style: "Every source_path is a relative images/<item>.png path with no parent traversal or absolute path.",
        },
        artificial_vectors: ArtificialVectors {
            model_id: MODEL_ID,
            dimensions: DIMENSIONS,
            artificial: true,
            semantic_quality_benchmark: false,
            construction: "Dimensions 0..2 are mean RGB, 3 is dark-pixel fraction, 4..7 are visual-category one-hot, and 8..15 are color one-hot; the corrupt row uses its intended pixels before truncation.",
        },
        selectivity,
        exact_duplicate_groups,
        seeded_near_duplicates: near_duplicates,
        mislabeled_items: vec![MislabeledItem {
            item_id: items[MISLABELED].id.clone(),
            relative_path: items[MISLABELED].source_path.clone(),
            stored_label: items[MISLABELED].label,
            visual_category: items[MISLABELED].category,
            expected_label: items[MISLABELED].category,
        }],
        corrupt_images,
        measured_exact_searches,
        table_version,
    })
}

fn items(count: usize) -> Result<Vec<Item>, Box<dyn std::error::Error>> {
    let mut items: Vec<Item> = Vec::with_capacity(count);
    for index in 0..count {
        let mut item = match index {
            EXACT_DUPLICATE => {
                let mut duplicate = items[EXACT_DUPLICATE_SOURCE].clone();
                duplicate.id = item_id(index);
                duplicate.description = format!(
                    "Original synthetic {} {} render {index:04}; byte-exact duplicate of {}.",
                    duplicate.color, duplicate.category, items[EXACT_DUPLICATE_SOURCE].id
                );
                duplicate.source_path = source_path(index);
                duplicate.exact_duplicate_of = Some(items[EXACT_DUPLICATE_SOURCE].id.clone());
                duplicate
            }
            NEAR_DUPLICATE => {
                let mut duplicate = items[NEAR_DUPLICATE_SOURCE].clone();
                duplicate.id = item_id(index);
                duplicate.description = format!(
                    "Original synthetic {} {} render {index:04}; one-channel near duplicate of {}.",
                    duplicate.color, duplicate.category, items[NEAR_DUPLICATE_SOURCE].id
                );
                duplicate.source_path = source_path(index);
                duplicate.exact_duplicate_of = None;
                duplicate.near_duplicate_of = Some(items[NEAR_DUPLICATE_SOURCE].id.clone());
                let offset = (10 * WIDTH as usize + 10) * 3;
                duplicate.pixels[offset] = duplicate.pixels[offset].wrapping_add(8);
                duplicate.vector =
                    artificial_vector(duplicate.category, duplicate.color, &duplicate.pixels);
                duplicate.bytes = encode_png(WIDTH, HEIGHT, &duplicate.pixels)?;
                duplicate.sha256 = sha256_hex(&duplicate.bytes);
                duplicate
            }
            _ => base_item(index)?,
        };
        if index == MISLABELED {
            item.label = "mug";
            if item.category == "mug" {
                item.label = "bottle";
            }
        }
        if index == CORRUPT {
            item.bytes.truncate(20);
            item.sha256 = sha256_hex(&item.bytes);
            item.media_status = "corrupt_truncated";
            item.width = None;
            item.height = None;
        }
        items.push(item);
    }
    Ok(items)
}

fn base_item(index: usize) -> Result<Item, Box<dyn std::error::Error>> {
    let category = CATEGORIES[index % CATEGORIES.len()];
    let (color, rgb) = COLORS[(index * 3 + index / CATEGORIES.len()) % COLORS.len()];
    let pixels = render(index, category, rgb);
    let bytes = encode_png(WIDTH, HEIGHT, &pixels)?;
    Ok(Item {
        id: item_id(index),
        category,
        color,
        description: format!("Original synthetic {color} {category} render {index:04}."),
        label: category,
        sha256: sha256_hex(&bytes),
        vector: artificial_vector(category, color, &pixels),
        source_path: source_path(index),
        source_kind: "original_synthetic_png",
        media_status: "ok",
        width: Some(WIDTH),
        height: Some(HEIGHT),
        exact_duplicate_of: None,
        near_duplicate_of: None,
        bytes,
        pixels,
    })
}

fn item_id(index: usize) -> String {
    format!("product-{index:04}")
}

fn source_path(index: usize) -> String {
    format!("images/product-{index:04}.png")
}

fn render(index: usize, category: &str, color: [u8; 3]) -> Vec<u8> {
    let background = [
        244_u8.saturating_sub((index % 5) as u8),
        243_u8.saturating_sub((index % 7) as u8),
        239_u8.saturating_sub((index % 3) as u8),
    ];
    let mut pixels = vec![0_u8; WIDTH as usize * HEIGHT as usize * 3];
    for y in 0..HEIGHT as i32 {
        for x in 0..WIDTH as i32 {
            let foreground = match category {
                "mug" => {
                    (12..44).contains(&x) && (20..49).contains(&y)
                        || (42..52).contains(&x)
                            && (25..44).contains(&y)
                            && !((45..49).contains(&x) && (29..40).contains(&y))
                        || (10..46).contains(&x) && (47..51).contains(&y)
                }
                "bottle" => {
                    (23..41).contains(&x) && (18..51).contains(&y)
                        || (27..37).contains(&x) && (10..20).contains(&y)
                        || (25..39).contains(&x) && (8..12).contains(&y)
                }
                "lamp" => {
                    (14..50).contains(&x)
                        && (12..31).contains(&y)
                        && x >= 14 + (y - 12)
                        && x <= 50 - (y - 12)
                        || (29..35).contains(&x) && (29..49).contains(&y)
                        || (19..45).contains(&x) && (47..52).contains(&y)
                }
                "speaker" => {
                    (16..48).contains(&x) && (10..53).contains(&y)
                        || (20..44).contains(&x)
                            && (34..50).contains(&y)
                            && ((x - 32) * (x - 32) + (y - 42) * (y - 42) < 64)
                }
                _ => unreachable!("fixed product categories"),
            };
            let accent = (x + y + index as i32) % 17 == 0;
            let shade = if accent { 0.82 } else { 1.0 };
            let rgb = if foreground {
                color.map(|channel| (f32::from(channel) * shade) as u8)
            } else {
                background
            };
            let offset = (y as usize * WIDTH as usize + x as usize) * 3;
            pixels[offset..offset + 3].copy_from_slice(&rgb);
        }
    }
    pixels
}

fn artificial_vector(category: &str, color: &str, pixels: &[u8]) -> Vec<f32> {
    let pixel_count = (pixels.len() / 3) as f32;
    let mut sums = [0_u64; 3];
    let mut dark = 0_usize;
    for pixel in pixels.as_chunks::<3>().0 {
        for channel in 0..3 {
            sums[channel] += u64::from(pixel[channel]);
        }
        if u16::from(pixel[0]) + u16::from(pixel[1]) + u16::from(pixel[2]) < 240 {
            dark += 1;
        }
    }
    let mut vector = vec![0.0; DIMENSIONS];
    for channel in 0..3 {
        vector[channel] = sums[channel] as f32 / (255.0 * pixel_count);
    }
    vector[3] = dark as f32 / pixel_count;
    let category_index = CATEGORIES
        .iter()
        .position(|candidate| *candidate == category)
        .unwrap();
    vector[4 + category_index] = 1.0;
    let color_index = COLORS
        .iter()
        .position(|candidate| candidate.0 == color)
        .unwrap();
    vector[8 + color_index] = 1.0;
    vector
}

fn encode_png(
    width: u32,
    height: u32,
    pixels: &[u8],
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let expected = width as usize * height as usize * 3;
    if pixels.len() != expected {
        return Err("RGB pixel buffer dimensions do not match".into());
    }
    let stride = width as usize * 3;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for row in pixels.chunks_exact(stride) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut header = Vec::with_capacity(13);
    header.extend_from_slice(&width.to_be_bytes());
    header.extend_from_slice(&height.to_be_bytes());
    header.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_chunk(&mut png, b"IHDR", &header);
    push_chunk(&mut png, b"IDAT", &zlib_stored(&raw));
    push_chunk(&mut png, b"IEND", &[]);
    Ok(png)
}

fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut output = vec![0x78, 0x01];
    let chunks = raw.chunks(u16::MAX as usize).collect::<Vec<_>>();
    for (index, chunk) in chunks.iter().enumerate() {
        let final_block = index + 1 == chunks.len();
        output.push(u8::from(final_block));
        let length = chunk.len() as u16;
        output.extend_from_slice(&length.to_le_bytes());
        output.extend_from_slice(&(!length).to_le_bytes());
        output.extend_from_slice(chunk);
    }
    output.extend_from_slice(&adler32(raw).to_be_bytes());
    output
}

fn push_chunk(output: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    output.extend_from_slice(&(data.len() as u32).to_be_bytes());
    output.extend_from_slice(kind);
    output.extend_from_slice(data);
    let mut checksum_input = Vec::with_capacity(4 + data.len());
    checksum_input.extend_from_slice(kind);
    checksum_input.extend_from_slice(data);
    output.extend_from_slice(&crc32(&checksum_input).to_be_bytes());
}

fn adler32(bytes: &[u8]) -> u32 {
    const MODULUS: u32 = 65_521;
    let mut a = 1_u32;
    let mut b = 0_u32;
    for byte in bytes {
        a = (a + u32::from(*byte)) % MODULUS;
        b = (b + a) % MODULUS;
    }
    (b << 16) | a
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (0_u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}

fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let bit_length = (bytes.len() as u64).wrapping_mul(8);
    let mut padded = bytes.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_length.to_be_bytes());
    let mut state = [
        0x6a09e667_u32,
        0xbb67ae85,
        0x3c6ef372,
        0xa54ff53a,
        0x510e527f,
        0x9b05688c,
        0x1f83d9ab,
        0x5be0cd19,
    ];
    for block in padded.as_chunks::<64>().0 {
        let mut words = [0_u32; 64];
        for (index, word) in words.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes(block[index * 4..index * 4 + 4].try_into().unwrap());
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let choice = (e & f) ^ (!e & g);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let sum0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let sum1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let temporary1 = h
                .wrapping_add(sum1)
                .wrapping_add(choice)
                .wrapping_add(K[index])
                .wrapping_add(words[index]);
            let temporary2 = sum0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temporary1);
            d = c;
            c = b;
            b = a;
            a = temporary1.wrapping_add(temporary2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut output = String::with_capacity(64);
    for value in state {
        write!(output, "{value:08x}").unwrap();
    }
    output
}

fn batch(items: &[Item]) -> Result<RecordBatch, Box<dyn std::error::Error>> {
    let element = Arc::new(Field::new("item", DataType::Float32, false));
    let schema = Arc::new(Schema::new(vec![
        Field::new("item_id", DataType::Utf8, false),
        Field::new("category", DataType::Utf8, false),
        Field::new("color", DataType::Utf8, false),
        Field::new("description", DataType::Utf8, false),
        Field::new("label", DataType::Utf8, false),
        Field::new("sha256", DataType::Utf8, false),
        Field::new("model_id", DataType::Utf8, false),
        Field::new(
            "vector",
            DataType::FixedSizeList(element.clone(), DIMENSIONS as i32),
            false,
        ),
        Field::new("source_path", DataType::Utf8, false),
        Field::new("source_kind", DataType::Utf8, false),
        Field::new("media_status", DataType::Utf8, false),
        Field::new("width", DataType::Int32, true),
        Field::new("height", DataType::Int32, true),
        Field::new("exact_duplicate_of", DataType::Utf8, true),
        Field::new("near_duplicate_of", DataType::Utf8, true),
    ]));
    let values =
        Float32Array::from_iter_values(items.iter().flat_map(|item| item.vector.iter().copied()));
    let vectors = FixedSizeListArray::try_new(element, DIMENSIONS as i32, Arc::new(values), None)?;
    Ok(RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|item| item.id.as_str()),
            )),
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|item| item.category),
            )),
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|item| item.color),
            )),
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|item| item.description.as_str()),
            )),
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|item| item.label),
            )),
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|item| item.sha256.as_str()),
            )),
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|_| MODEL_ID),
            )),
            Arc::new(vectors),
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|item| item.source_path.as_str()),
            )),
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|item| item.source_kind),
            )),
            Arc::new(StringArray::from_iter_values(
                items.iter().map(|item| item.media_status),
            )),
            Arc::new(Int32Array::from(
                items
                    .iter()
                    .map(|item| item.width.map(|value| value as i32))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(Int32Array::from(
                items
                    .iter()
                    .map(|item| item.height.map(|value| value as i32))
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                items
                    .iter()
                    .map(|item| item.exact_duplicate_of.as_deref())
                    .collect::<Vec<_>>(),
            )),
            Arc::new(StringArray::from(
                items
                    .iter()
                    .map(|item| item.near_duplicate_of.as_deref())
                    .collect::<Vec<_>>(),
            )),
        ],
    )?)
}

fn reader(batch: RecordBatch) -> Box<dyn arrow_array::RecordBatchReader + Send> {
    let schema = batch.schema();
    Box::new(RecordBatchIterator::new(
        vec![Ok(batch)].into_iter(),
        schema,
    ))
}

fn exact_duplicate_groups(items: &[Item]) -> Vec<ExactDuplicateGroup> {
    let mut groups = BTreeMap::<&str, Vec<&Item>>::new();
    for item in items {
        groups.entry(&item.sha256).or_default().push(item);
    }
    groups
        .into_values()
        .filter(|group| group.len() > 1)
        .map(|group| ExactDuplicateGroup {
            sha256: group[0].sha256.clone(),
            byte_length: group[0].bytes.len(),
            item_ids: group.iter().map(|item| item.id.clone()).collect(),
            relative_paths: group.iter().map(|item| item.source_path.clone()).collect(),
        })
        .collect()
}

async fn similarity_probe(
    adapter: &LanceAdapter,
    query_id: &'static str,
    index: usize,
    items: &[Item],
) -> Result<SimilarityProbe, Box<dyn std::error::Error>> {
    let query = &items[index];
    let mut request = SearchRequest::new("products", "vector", query.vector.clone());
    request.k = 4;
    request.mode = SearchMode::Exact;
    request.metric = DistanceMetric::L2;
    request.projection = vec!["item_id".to_owned()];
    let result = adapter.search(request, Default::default()).await?;
    let execution = result.provenance.execution;
    let batches = result.stream.try_collect::<Vec<_>>().await?;
    let by_id = items
        .iter()
        .map(|item| (item.id.as_str(), item))
        .collect::<BTreeMap<_, _>>();
    let mut hits = Vec::new();
    for batch in batches {
        let ids = batch
            .column_by_name("item_id")
            .ok_or("item_id missing")?
            .as_string::<i32>();
        let distances = batch
            .column_by_name("_distance")
            .ok_or("_distance missing")?
            .as_any()
            .downcast_ref::<Float32Array>()
            .ok_or("_distance is not Float32")?;
        for row in 0..batch.num_rows() {
            let id = ids.value(row);
            let item = by_id.get(id).ok_or("search returned an unknown item")?;
            let classification = if item.id == query.id {
                "self"
            } else if item.sha256 == query.sha256 {
                "exact_duplicate"
            } else {
                "similarity_candidate"
            };
            hits.push(SimilarityHit {
                rank: hits.len() + 1,
                item_id: item.id.clone(),
                distance: distances.value(row),
                sha256: item.sha256.clone(),
                relative_path: item.source_path.clone(),
                classification,
            });
        }
    }
    Ok(SimilarityProbe {
        query_id,
        query_item_id: query.id.clone(),
        query_vector: query.vector.clone(),
        k: 4,
        metric: "l2",
        search_mode: SearchMode::Exact,
        execution,
        artificial_vectors: true,
        hits,
    })
}

fn validate_probes(
    probes: &[SimilarityProbe],
    items: &[Item],
) -> Result<(), Box<dyn std::error::Error>> {
    if probes
        .iter()
        .any(|probe| probe.execution != SearchExecution::Exact)
    {
        return Err("media probes did not use exact native search".into());
    }
    let exact = &probes[0];
    let pair = exact
        .hits
        .iter()
        .take(2)
        .map(|hit| hit.item_id.as_str())
        .collect::<BTreeSet<_>>();
    if pair
        != BTreeSet::from([
            items[EXACT_DUPLICATE_SOURCE].id.as_str(),
            items[EXACT_DUPLICATE].id.as_str(),
        ])
        || exact.hits.iter().take(2).any(|hit| hit.distance != 0.0)
    {
        return Err(
            "exact duplicate probe did not return the byte-identical pair at zero distance".into(),
        );
    }
    if !exact.hits.iter().any(|hit| {
        hit.item_id == items[EXACT_DUPLICATE].id && hit.classification == "exact_duplicate"
    }) {
        return Err("exact duplicate hit was not classified from byte hashes".into());
    }
    let near = &probes[1];
    if near.hits.get(1).map(|hit| hit.item_id.as_str()) != Some(items[NEAR_DUPLICATE].id.as_str())
        || near.hits[1].classification != "similarity_candidate"
        || near.hits[1].distance <= 0.0
    {
        return Err(
            "near duplicate probe did not measure its distinct similarity candidate at rank two"
                .into(),
        );
    }
    Ok(())
}

fn selectivity(items: &[Item]) -> Selectivity {
    let mut selectivity = Selectivity {
        categories: BTreeMap::new(),
        colors: BTreeMap::new(),
        labels: BTreeMap::new(),
        media_status: BTreeMap::new(),
    };
    for item in items {
        *selectivity.categories.entry(item.category).or_default() += 1;
        *selectivity.colors.entry(item.color).or_default() += 1;
        *selectivity.labels.entry(item.label).or_default() += 1;
        *selectivity
            .media_status
            .entry(item.media_status)
            .or_default() += 1;
    }
    selectivity
}

fn l2_distance(left: &[f32], right: &[f32]) -> f32 {
    left.iter()
        .zip(right)
        .map(|(left, right)| {
            let delta = left - right;
            delta * delta
        })
        .sum()
}

fn parse_arguments(
    arguments: impl IntoIterator<Item = String>,
) -> Result<Option<Arguments>, Box<dyn std::error::Error>> {
    let mut output = None;
    let mut overwrite = false;
    let mut items = DEFAULT_ITEMS;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--output" => {
                output = Some(PathBuf::from(
                    arguments.next().ok_or("--output needs a directory")?,
                ))
            }
            "--overwrite" => overwrite = true,
            "--items" => {
                let value = arguments.next().ok_or("--items needs a number")?;
                items = value.parse()?;
            }
            "--help" | "-h" => return Ok(None),
            _ => return Err(format!("unknown argument {argument}").into()),
        }
    }
    let output = output.ok_or("--output is required")?;
    if output.as_os_str().is_empty() || output.parent().is_none() {
        return Err("--output must name a non-root disposable directory".into());
    }
    if !(MIN_ITEMS..=MAX_ITEMS).contains(&items) {
        return Err(format!("--items must be in {MIN_ITEMS}..={MAX_ITEMS}").into());
    }
    Ok(Some(Arguments {
        output,
        overwrite,
        items,
    }))
}

fn usage() -> String {
    format!(
        "Usage: generate-media-demo --output <new-directory> [--overwrite] [--items {MIN_ITEMS}..={MAX_ITEMS}]\nDefaults to {DEFAULT_ITEMS} original synthetic PNG items with measured hashes and exact-search similarity probes."
    )
}

fn prepare_output(output: &Path, overwrite: bool) -> Result<(), Box<dyn std::error::Error>> {
    if output.exists() {
        let metadata = fs::symlink_metadata(output)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err("--output must be a real directory, not a file or symlink".into());
        }
        if !overwrite {
            return Err("output already exists; choose a new directory or explicitly pass --overwrite for a prior media demo".into());
        }
        verify_marker(output)?;
        for name in ["products.lance", "images", "manifest.json"] {
            let path = output.join(name);
            if path.is_dir() {
                fs::remove_dir_all(path)?;
            } else if path.exists() {
                fs::remove_file(path)?;
            }
        }
    }
    fs::create_dir_all(output)?;
    Ok(())
}

fn verify_marker(output: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let marker = output.join("manifest.json");
    if !marker.is_file() {
        return Err("--overwrite requires this generator's manifest.json marker".into());
    }
    let value: serde_json::Value = serde_json::from_slice(&fs::read(marker)?)?;
    if value.get("generator").and_then(serde_json::Value::as_str) != Some(GENERATOR_ID) {
        return Err("--overwrite refuses a manifest belonging to another generator".into());
    }
    Ok(())
}

fn path(output: &Path) -> Result<&str, Box<dyn std::error::Error>> {
    output
        .to_str()
        .ok_or_else(|| "demo output path is not valid Unicode".into())
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), Box<dyn std::error::Error>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    fs::write(path, bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_encoding_is_deterministic_and_inspectable() {
        let first = base_item(0).unwrap();
        let second = base_item(0).unwrap();
        assert_eq!(first.bytes, second.bytes);
        let descriptor = inspect_bytes(&first.bytes).unwrap();
        assert_eq!(descriptor.dimensions.unwrap().width, WIDTH);
        assert_eq!(descriptor.dimensions.unwrap().height, HEIGHT);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn hashes_and_controlled_items_match_the_bytes() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let items = items(MIN_ITEMS).unwrap();
        assert_eq!(items[1].sha256, items[2].sha256);
        assert_eq!(items[1].bytes, items[2].bytes);
        assert_ne!(items[3].sha256, items[4].sha256);
        assert_ne!(items[3].bytes, items[4].bytes);
        assert!(l2_distance(&items[3].vector, &items[4].vector) > 0.0);
        assert_ne!(items[MISLABELED].label, items[MISLABELED].category);
        assert_eq!(items[CORRUPT].bytes.len(), 20);
        assert!(inspect_bytes(&items[CORRUPT].bytes).is_err());
        assert!(
            exact_duplicate_groups(&items)
                .iter()
                .any(|group| group.item_ids == ["product-0001", "product-0002"])
        );
    }

    #[test]
    fn source_paths_are_relative_and_bounded() {
        let items = items(MIN_ITEMS).unwrap();
        for item in items {
            let path = Path::new(&item.source_path);
            assert!(!path.is_absolute());
            assert_eq!(path.components().count(), 2);
            assert!(!item.source_path.contains(".."));
        }
        assert!(
            parse_arguments([
                "--output".to_owned(),
                "/tmp/media".to_owned(),
                "--items".to_owned(),
                "2".to_owned()
            ])
            .is_err()
        );
        assert!(parse_arguments(Vec::<String>::new()).is_err());
    }

    #[test]
    fn overwrite_requires_the_matching_marker_and_preserves_unrelated_files() {
        let temp = tempfile::tempdir().unwrap();
        let output = temp.path().join("demo");
        fs::create_dir(&output).unwrap();
        assert!(prepare_output(&output, false).is_err());
        assert!(prepare_output(&output, true).is_err());
        fs::write(
            output.join("manifest.json"),
            br#"{"generator":"generate-index-demo"}"#,
        )
        .unwrap();
        assert!(prepare_output(&output, true).is_err());
        fs::write(
            output.join("manifest.json"),
            br#"{"generator":"generate-media-demo"}"#,
        )
        .unwrap();
        fs::create_dir(output.join("images")).unwrap();
        fs::write(output.join("images/old.png"), b"old").unwrap();
        fs::write(output.join("keep.txt"), b"keep").unwrap();
        prepare_output(&output, true).unwrap();
        assert!(!output.join("images").exists());
        assert_eq!(fs::read(output.join("keep.txt")).unwrap(), b"keep");
    }
}
