//! `disturbance`, the terminal front end to disturbance-core.
//!
//! Three commands.
//!
//! `run` does the whole check on a boundary file or a test square and writes
//! the map layers as PNG, the flagged patches as CSV and everything else as
//! JSON, then prints the time each stage took.
//!
//!   cargo run --release -p disturbance-cli -- run --geojson boundary.geojson --out results
//!   cargo run --release -p disturbance-cli -- run --ha 25600
//!
//! `bytes` reads only the image headers and reports how many bytes the
//! checker's pixel reads cost, against reading every band at 20 m. No pixels
//! are downloaded.
//!
//!   cargo run --release -p disturbance-cli -- bytes --ha 25600
//!
//! `embed` scores how far each 10 m pixel's AlphaEarth year summary moved
//! between two years, 1 minus cosine similarity, and writes it as a float
//! GeoTIFF. It reads the per-zone file index in `site/aef/` unless
//! `--aef-index` names another folder.
//!
//!   cargo run --release -p disturbance-cli -- embed --geojson boundary.geojson --years 2018/2024 --out results
//!
//! Rust notes for this file.
//! `async fn` and `.await` work as in Python's asyncio: a download is started,
//! and the program does other work until the bytes arrive. Tokio is the
//! runtime that runs them, the counterpart of `asyncio.run`. A closure such as
//! `|o| o.cloud_cover` is an unnamed function, like `function(o) o$cloud_cover`
//! in R or `lambda o: o.cloud_cover` in Python.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use disturbance_core::cog::{self, Cog, Traffic};
use disturbance_core::defaults::Sensor;
use disturbance_core::run::{self, Aoi, RunParams};
use disturbance_core::grid::{self, BLOCK_SIZE, GRID_RESOLUTION};
use disturbance_core::stac::{self, Band, Host, Observation, SearchParams};
use futures::stream::{self, StreamExt};

/// Simultaneous header reads, the checker's `READ_CONCURRENCY`.
const CONCURRENCY: usize = 12;
/// Observations per window whose blue, green, AOT and WVP the checker reads,
/// its `RGB_OBSERVATION_COUNT`.
const RGB_OBSERVATION_COUNT: usize = 3;
/// Bands read for every observation with the SCL mask: the five index bands
/// and SCL, the checker's `assetsFor("scl")`.
const ANALYSIS_BANDS: [Band; 6] = [Band::Red, Band::Nir, Band::Nir08, Band::Swir16, Band::Swir22, Band::Scl];
/// Bands read only for the RGB subset, its `RGB_EXTRA_BANDS` and `ATMOSPHERE_BANDS`.
const EXTRA_BANDS: [Band; 4] = [Band::Blue, Band::Green, Band::Aot, Band::Wvp];

struct Args {
    command: String,
    geojson: Option<String>,
    out: Option<String>,
    normalise: bool,
    coarse_read: bool,
    sensor: Sensor,
    hosts: Vec<Host>,
    ha: f64,
    lat: f64,
    lon: f64,
    pre: (String, String),
    post: (String, String),
    max_cloud: f64,
    years: (u16, u16),
    aef_index: String,
}

fn usage() -> ! {
    eprintln!(
        "usage: disturbance run|bytes|embed [--host earth-search|planetary-computer|both] [--geojson FILE] [--ha 1600] \
         [--lat 44.0] [--lon -122.5] [--pre 2024-08-01/2024-09-01] [--post 2025-08-01/2025-09-01] [--max-cloud 30] \
         [--no-shift] [--coarse] [--sensor optical|radar] [--years 2018/2024] [--aef-index FOLDER] [--out FOLDER]"
    );
    std::process::exit(2)
}

fn parse_args() -> Args {
    let mut args = Args {
        command: String::new(),
        geojson: None,
        out: None,
        normalise: true,
        coarse_read: false,
        sensor: Sensor::Sentinel2,
        hosts: vec![Host::EarthSearch, Host::PlanetaryComputer],
        ha: 1600.0,
        lat: 44.0,
        lon: -122.5,
        pre: ("2024-08-01".into(), "2024-09-01".into()),
        post: ("2025-08-01".into(), "2025-09-01".into()),
        max_cloud: 30.0,
        years: (2018, 2024),
        aef_index: "site/aef".into(),
    };
    let raw: Vec<String> = std::env::args().skip(1).collect();
    args.command = match raw.first().map(String::as_str) {
        Some("bytes") => "bytes".into(),
        Some("embed") => "embed".into(),
        Some("run") => {
            args.hosts = vec![Host::EarthSearch];
            "run".into()
        }
        _ => usage(),
    };
    let window = |v: &str| match v.split_once('/') {
        Some((a, b)) => (a.to_string(), b.to_string()),
        None => usage(),
    };
    let mut i = 1;
    while i < raw.len() {
        if raw[i] == "--no-shift" {
            args.normalise = false;
            i += 1;
            continue;
        }
        if raw[i] == "--coarse" {
            args.coarse_read = true;
            i += 1;
            continue;
        }
        let value = raw.get(i + 1).cloned().unwrap_or_else(|| usage());
        let number = || value.parse::<f64>().unwrap_or_else(|_| usage());
        match raw[i].as_str() {
            "--host" => {
                args.hosts = match value.as_str() {
                    "earth-search" => vec![Host::EarthSearch],
                    "planetary-computer" => vec![Host::PlanetaryComputer],
                    "both" => vec![Host::EarthSearch, Host::PlanetaryComputer],
                    _ => usage(),
                }
            }
            "--sensor" => {
                args.sensor = match value.as_str() {
                    "optical" | "sentinel-2" => Sensor::Sentinel2,
                    "radar" | "sentinel-1" => Sensor::Sentinel1,
                    _ => usage(),
                }
            }
            "--ha" => args.ha = number(),
            "--lat" => args.lat = number(),
            "--lon" => args.lon = number(),
            "--max-cloud" => args.max_cloud = number(),
            "--pre" => args.pre = window(&value),
            "--post" => args.post = window(&value),
            "--geojson" => args.geojson = Some(value.clone()),
            "--out" => args.out = Some(value.clone()),
            "--aef-index" => args.aef_index = value.clone(),
            "--years" => {
                let (a, b) = window(&value);
                args.years = (a.parse().unwrap_or_else(|_| usage()), b.parse().unwrap_or_else(|_| usage()));
            }
            _ => usage(),
        }
        i += 2;
    }
    args
}

/// A square of the given area centred on a point, in degrees as west, south,
/// east, north. The same square as bench/checker-timing.ts.
fn square(lat: f64, lon: f64, ha: f64) -> [f64; 4] {
    let side = ha.sqrt() * 100.0;
    let d_lat = side / 111_132.0 / 2.0;
    let d_lon = side / (111_320.0 * lat.to_radians().cos()) / 2.0;
    [lon - d_lon, lat - d_lat, lon + d_lon, lat + d_lat]
}

/// The checker's `rgbSubsetOf`: the three least cloudy observations, ties in
/// date order because JavaScript's sort is stable.
fn rgb_subset(observations: &[Observation]) -> BTreeSet<usize> {
    let mut order: Vec<usize> = (0..observations.len()).collect();
    order.sort_by(|&a, &b| observations[a].cloud_cover.total_cmp(&observations[b].cloud_cover));
    order.into_iter().take(RGB_OBSERVATION_COUNT).collect()
}

/// One band of one scene that the checker reads.
struct Read {
    band: Band,
    url: String,
}

fn reads_for(observations: &[Observation]) -> Vec<Read> {
    let subset = rgb_subset(observations);
    let mut reads = Vec::new();
    for (i, observation) in observations.iter().enumerate() {
        let bands = ANALYSIS_BANDS
            .iter()
            .chain(if subset.contains(&i) { EXTRA_BANDS.iter() } else { [].iter() });
        for &band in bands {
            for scene in &observation.scenes {
                if let Some(url) = scene.hrefs.get(&band) {
                    reads.push(Read { band, url: url.clone() });
                }
            }
        }
    }
    reads
}

/// Totals for one band across every file read.
#[derive(Default)]
struct Tally {
    files: usize,
    native: f64,
    /// Tile sizes seen across the files, which can differ between scenes.
    tiles: BTreeSet<(u32, u32)>,
    compression: String,
    /// Tiles at the level geotiff.js picks, each fetched once per run.
    js_unique: u64,
    /// The same, widened to geotiff.js's 64 KiB blocks.
    js_blocks: u64,
    /// The same tiles counted again for every 512 pixel block that touches them.
    js_per_block: u64,
    /// Tiles at the 20 m level, each fetched once per run.
    at_20m: u64,
    /// The pixels the method uses, uncompressed.
    raw: u64,
}

fn mb(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / 1e6)
}

async fn bytes_host(client: &reqwest::Client, host: Host, args: &Args) -> Result<(), String> {
    let bbox = square(args.lat, args.lon, args.ha);
    let params = |w: &(String, String)| SearchParams {
        bbox,
        start: w.0.clone(),
        end: w.1.clone(),
        max_cloud: args.max_cloud,
    };

    // Named first, so both searches can borrow them for as long as they run.
    let (pre_params, post_params) = (params(&args.pre), params(&args.post));
    let clock = Instant::now();
    let (mut pre_all, mut post_all) = futures::try_join!(
        stac::search(client, host, &pre_params),
        stac::search(client, host, &post_params),
    )?;
    let search_seconds = clock.elapsed().as_secs_f64();
    if host == Host::PlanetaryComputer {
        let token = stac::planetary_computer_token(client).await?;
        stac::sign(&mut pre_all, &token);
        stac::sign(&mut post_all, &token);
    }

    let natural = grid::utm_epsg_for_lon_lat((bbox[0] + bbox[2]) / 2.0, (bbox[1] + bbox[3]) / 2.0);
    let all: Vec<_> = pre_all.iter().chain(post_all.iter()).cloned().collect();
    let epsg = stac::best_epsg_for(&all, natural).unwrap_or(natural);
    let target = grid::grid_for_bounds(epsg, bbox, GRID_RESOLUTION)?;
    let blocks = grid::blocks_for(&target, BLOCK_SIZE);

    let pre = stac::observations_on_grid(&pre_all, epsg);
    let post = stac::observations_on_grid(&post_all, epsg);
    let offsets: BTreeSet<String> = pre
        .iter()
        .chain(post.iter())
        .flat_map(|o| o.scenes.iter())
        .map(|s| format!("{}", s.boa_offset_correction()))
        .collect();

    let reads: Vec<Read> = reads_for(&pre).into_iter().chain(reads_for(&post)).collect();

    // Headers, twelve at a time.
    let traffic = Traffic::default();
    let clock = Instant::now();
    let urls: BTreeSet<String> = reads.iter().map(|r| r.url.clone()).collect();
    let opened: Vec<Result<Cog, String>> = stream::iter(urls)
        .map(|url| {
            let traffic = &traffic;
            async move { cog::open(client, &url, traffic).await }
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    let header_seconds = clock.elapsed().as_secs_f64();
    let mut cogs: HashMap<String, Cog> = HashMap::new();
    for result in opened {
        let c = result?;
        cogs.insert(c.url.clone(), c);
    }

    let mut tallies: BTreeMap<Band, Tally> = BTreeMap::new();
    for read in &reads {
        let c = &cogs[&read.url];
        let t = tallies.entry(read.band).or_default();
        let js = c.level_geotiff_js(GRID_RESOLUTION);
        let l20 = c.level_at_most(GRID_RESOLUTION);
        let mut js_tiles = BTreeSet::new();
        let mut tiles_20 = BTreeSet::new();
        for block in &blocks {
            let these: BTreeSet<usize> = c.window_tiles(js, block.bbox).into_iter().collect();
            t.js_per_block += c.tile_bytes(js, &these);
            js_tiles.extend(these);
            tiles_20.extend(c.window_tiles(l20, block.bbox));
        }
        t.files += 1;
        t.native = c.levels[0].resolution;
        t.tiles.insert((c.levels[js].tile_width, c.levels[js].tile_height));
        t.compression = match c.levels[0].compression { 8 | 32946 => "Deflate".into(), 1 => "None".into(), n => n.to_string() };
        t.js_unique += c.tile_bytes(js, &js_tiles);
        t.js_blocks += c.block_rounded_bytes(js, &js_tiles, 65_536);
        t.at_20m += c.tile_bytes(l20, &tiles_20);
        let bytes_per_pixel = if read.band == Band::Scl { 1 } else { 2 };
        t.raw += target.width as u64 * target.height as u64 * bytes_per_pixel;
    }

    println!("{}, {} ha square at {}, {}", host.name(), args.ha, args.lat, args.lon);
    println!(
        "  grid EPSG:{epsg} {} x {} px at 20 m, {} blocks; observations {}+{}; band reads {}; DN offsets subtracted {:?}",
        target.width,
        target.height,
        blocks.len(),
        pre.len(),
        post.len(),
        reads.len(),
        offsets
    );
    println!(
        "  search {search_seconds:.2} s; headers {header_seconds:.2} s, {} files, {} requests, {} MB",
        cogs.len(),
        traffic.requests(),
        mb(traffic.bytes())
    );
    println!("  band  files native tile       compression  geotiff.js MB: once | 64 KiB blocks | per block   20 m MB  uncompressed MB");
    let mut total = Tally::default();
    for (band, t) in &tallies {
        println!(
            "  {:<5} {:>5} {:>4.0} m {:<10} {:<12} {:>10} | {:>13} | {:>9}   {:>7}  {:>9}",
            band.esa_name(),
            t.files,
            t.native,
            t.tiles.iter().map(|(w, _)| w.to_string()).collect::<Vec<_>>().join(","),
            t.compression,
            mb(t.js_unique),
            mb(t.js_blocks),
            mb(t.js_per_block),
            mb(t.at_20m),
            mb(t.raw)
        );
        total.files += t.files;
        total.js_unique += t.js_unique;
        total.js_blocks += t.js_blocks;
        total.js_per_block += t.js_per_block;
        total.at_20m += t.at_20m;
        total.raw += t.raw;
    }
    println!(
        "  total {:>5}                                 {:>10} | {:>13} | {:>9}   {:>7}  {:>9}",
        total.files,
        mb(total.js_unique),
        mb(total.js_blocks),
        mb(total.js_per_block),
        mb(total.at_20m),
        mb(total.raw)
    );
    Ok(())
}

/// The whole check, with files written to `--out` if given.
async fn run_check(client: &reqwest::Client, host: Host, args: &Args) -> Result<(), String> {
    let aoi = match &args.geojson {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            let geometry = serde_json::from_str(&text).map_err(|e| format!("{path} is not GeoJSON: {e}"))?;
            Aoi::Geojson { geometry }
        }
        None => Aoi::Rectangle { bbox: square(args.lat, args.lon, args.ha) },
    };
    let params = RunParams {
        aoi,
        pre_start: args.pre.0.clone(),
        pre_end: args.pre.1.clone(),
        post_start: args.post.0.clone(),
        post_end: args.post.1.clone(),
        host,
        normalise: args.normalise,
        max_cloud: args.max_cloud,
        mask: Default::default(),
        concurrency: 12,
        coarse_read: args.coarse_read,
        sensor: args.sensor,
        breaks: Default::default(),
        label: String::new(),
    };
    let progress = |message: &str, fraction: f64| eprintln!("  {:>3.0}%  {message}", fraction * 100.0);
    let (result, analysis) = run::run(client, &params, &progress).await?;

    let s = &result.stats;
    println!("{}, EPSG:{} grid {} x {} px, observations {}+{}", result.host, result.epsg, result.grid_width, result.grid_height, result.pre.len(), result.post.len());
    println!(
        "  total {:.2} s = search {:.2} + headers {:.2} + download {:.2} + decode {:.2} + method {:.2} + draw {:.2}",
        s.total_s, s.search_s, s.headers_s, s.download_s, s.decode_s, s.method_s, s.draw_s
    );
    println!("  {} requests, {} MB, {} files, {} blocks", s.requests, mb(s.bytes), s.files, s.blocks);
    for d in &result.deltas {
        println!(
            "  {}: shift {} ({:+.4}), breaks used {:.4}/{:.4}/{:.4}, class pixel counts for the port check {:?}, {} flagged patches",
            d.id.name(),
            if d.normalisation.method == "median" { "taken off the pixels" } else if d.breaks_used == d.breaks_set { "not applied" } else { "applied" },
            d.normalisation.offset,
            d.breaks_used.low,
            d.breaks_used.moderate,
            d.breaks_used.high,
            d.class_counts,
            d.patches_total
        );
    }
    for w in &result.warnings {
        println!("  warning: {w}");
    }
    for d in &result.diagnostics {
        println!("  check ({:?}): {}", d.severity, d.title);
    }

    if let Some(out) = &args.out {
        std::fs::create_dir_all(out).map_err(|e| format!("{out}: {e}"))?;
        for layer in &result.layers {
            std::fs::write(format!("{out}/{}.png", layer.key), &layer.png).map_err(|e| e.to_string())?;
        }
        let mut csv = String::from("delta,meaning,class,latitude,longitude,peak_value,pre_window,post_window\n");
        for p in &result.patches {
            csv += &format!(
                "{},{},{},{:.6},{:.6},{:.3},{}/{},{}/{}\n",
                p.delta.name(),
                result.deltas.iter().find(|d| d.id == p.delta).map(|d| d.meaning.as_str()).unwrap_or(""),
                if p.class == 3 { "high" } else { "moderate" },
                p.lat,
                p.lon,
                p.peak,
                args.pre.0,
                args.pre.1,
                args.post.0,
                args.post.1
            );
        }
        for (name, tif) in disturbance_core::geotiff::run_files(&result, &analysis) {
            std::fs::write(format!("{out}/{name}"), tif).map_err(|e| e.to_string())?;
        }
        std::fs::write(format!("{out}/flagged-patches.csv"), csv).map_err(|e| e.to_string())?;
        let json = serde_json::to_string_pretty(&result).map_err(|e| e.to_string())?;
        std::fs::write(format!("{out}/result.json"), json).map_err(|e| e.to_string())?;
        println!("  wrote {out}/");
    }
    Ok(())
}

/// The embedding change between two years, with a GeoTIFF written to
/// `--out` if given.
async fn run_embed(client: &reqwest::Client, args: &Args) -> Result<(), String> {
    use disturbance_core::{embeddings, rasterize};
    let started = Instant::now();
    let geometry: Option<serde_json::Value> = match &args.geojson {
        Some(path) => {
            let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
            Some(serde_json::from_str(&text).map_err(|e| format!("{path} is not GeoJSON: {e}"))?)
        }
        None => None,
    };
    let bounds = match &geometry {
        Some(g) => rasterize::bounds_of(g).ok_or("the boundary holds no polygon")?,
        None => square(args.lat, args.lon, args.ha),
    };
    let epsg = grid::utm_epsg_for_lon_lat((bounds[0] + bounds[2]) / 2.0, (bounds[1] + bounds[3]) / 2.0);
    let target = grid::grid_for_bounds(epsg, bounds, embeddings::RESOLUTION)?;
    let inside = match &geometry {
        Some(g) => rasterize::rasterize_aoi(g, &target)?,
        None => None,
    };
    let index_path = format!("{}/{}.csv", args.aef_index, embeddings::zone_name(epsg));
    let index_text = std::fs::read_to_string(&index_path).map_err(|e| format!("{index_path}: {e}"))?;
    let index = embeddings::parse_index(&index_text)?;
    let traffic = Traffic::default();
    let (a, b) = args.years;
    let result = embeddings::change(client, &index, a, b, &target, inside.as_deref(), &traffic).await?;

    println!("AlphaEarth embeddings {a} to {b}, EPSG:{epsg} grid {} x {} px at 10 m", target.width, target.height);
    println!(
        "  {:.2} s, {} files, {} requests, {} MB",
        started.elapsed().as_secs_f64(),
        result.files,
        result.requests,
        mb(result.bytes)
    );
    match embeddings::summary(&result.change) {
        Some((n, [p50, p90, p99])) => println!("  {n} pixels scored; 1 - cosine similarity median {p50:.4}, 90th {p90:.4}, 99th {p99:.4}"),
        None => println!("  no pixel scored"),
    }
    if let Some(out) = &args.out {
        std::fs::create_dir_all(out).map_err(|e| format!("{out}: {e}"))?;
        let name = format!("{out}/embedding-change-{a}-{b}.tif");
        std::fs::write(&name, disturbance_core::geotiff::float_band(&target, &result.change)).map_err(|e| e.to_string())?;
        println!("  wrote {name}");
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let args = parse_args();
    let client = reqwest::Client::builder()
        .user_agent("disturbance-rust/0.1")
        .build()
        .expect("HTTP client");
    if args.command == "embed" {
        if let Err(e) = run_embed(&client, &args).await {
            eprintln!("embed: {e}");
            std::process::exit(1);
        }
        return;
    }
    for &host in &args.hosts {
        let outcome = if args.command == "run" {
            run_check(&client, host, &args).await
        } else {
            bytes_host(&client, host, &args).await
        };
        if let Err(e) = outcome {
            eprintln!("{}: {e}", host.name());
            std::process::exit(1);
        }
    }
}
