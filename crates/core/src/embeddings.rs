//! Satellite embeddings: how far each 10 m pixel's year summary moved
//! between two years, from Google's AlphaEarth Foundations annual layers.
//!
//! An embedding is 64 numbers per pixel that summarise a whole year of
//! Sentinel-1, Sentinel-2, Landsat and other observations. Pixels that
//! behaved alike over the year have similar numbers. The change score here
//! is 1 minus the cosine similarity of a pixel's two years: 0 when the year
//! summary did not move, rising towards 2 as it reverses. It is a second,
//! model-based line of evidence beside the index deltas, not a replacement
//! for them, and it has no SOP thresholds.
//!
//! Data. The layers are cloud-optimised GeoTIFFs on Source Cooperative, CC-BY
//! 4.0, read over HTTP as the Sentinel files are:
//! https://source.coop/tge-labs/aef. Each file is 8192 x 8192 pixels at 10 m
//! in one UTM zone, 64 signed 8-bit bands stored one after another, Zstandard
//! compressed, with its first row on the southern edge. Which file covers a
//! place, per year, comes from a small per-zone index in `site/aef/`, built
//! from the publisher's `aef_index.gpkg` by `site/aef/build-index.sh`.
//!
//! Rust notes for this file. `&[IndexTile]` is a borrowed view of a list:
//! the function reads it without taking it over, as R passes a vector without
//! copying it until it is changed. `buffer_unordered(n)` runs up to n
//! downloads at once and hands each back as it finishes.

use std::collections::HashMap;

use futures::stream::{self, StreamExt};

use crate::cog::{self, Traffic};
use crate::grid::{self, TargetGrid};
use crate::run::{Aoi, Layer};
use crate::{rasterize, render};

/// Where the annual layers are published.
pub const AEF_BASE: &str = "https://data.source.coop/tge-labs/aef/v1/annual";
/// Bands per pixel.
pub const BANDS: usize = 64;
/// Pixel size of the layers, in metres.
pub const RESOLUTION: f64 = 10.0;
/// First and last years published, checked on 3 December 2026.
pub const YEARS: (u16, u16) = (2017, 2025);
/// Band tiles downloaded at once.
const CONCURRENCY: usize = 12;

/// One file of the index: its year, its path under `AEF_BASE` and its
/// bounds in the zone's UTM metres as west, south, east, north.
#[derive(Clone, Debug)]
pub struct IndexTile {
    pub year: u16,
    pub path: String,
    pub bbox: [f64; 4],
}

/// The index file name for a UTM zone code: 32610 is `10N`, 32755 is `55S`.
pub fn zone_name(epsg: u32) -> String {
    format!("{}{}", epsg % 100, if epsg / 100 == 327 { "S" } else { "N" })
}

/// Read one zone's index, a CSV of year, path, west, south, east, north.
pub fn parse_index(text: &str) -> Result<Vec<IndexTile>, String> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate().skip(1) {
        if line.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(',').collect();
        let num = |i: usize| f.get(i).and_then(|v| v.trim().parse::<f64>().ok());
        let (Some(year), Some(path), Some(w), Some(s), Some(e), Some(no)) =
            (num(0), f.get(1), num(2), num(3), num(4), num(5))
        else {
            return Err(format!("embedding index line {} is not year,path,west,south,east,north", n + 1));
        };
        out.push(IndexTile { year: year as u16, path: path.trim().to_string(), bbox: [w, s, e, no] });
    }
    Ok(out)
}

fn overlaps(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// Files of one year that touch a box in the zone's metres.
pub fn files_for(index: &[IndexTile], year: u16, bbox: [f64; 4]) -> Vec<&IndexTile> {
    index.iter().filter(|t| t.year == year && overlaps(t.bbox, bbox)).collect()
}

/// A stored value as the analysis-ready number, following the publisher's
/// rule: divide by 127.5, square, keep the sign. -128 is no data.
pub fn dequantize(v: i8) -> f32 {
    if v == -128 {
        return f32::NAN;
    }
    let x = v as f32 / 127.5;
    x * x * x.signum()
}

/// What one change run found.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct ChangeResult {
    pub year_a: u16,
    pub year_b: u16,
    /// 1 minus cosine similarity per grid pixel, row by row from the top
    /// left; NaN outside the boundary or where either year has no data.
    pub change: Vec<f32>,
    pub files: usize,
    pub requests: u64,
    pub bytes: u64,
}

/// Sums kept per grid pixel while the 64 bands stream past.
struct Sums {
    dot: Vec<f32>,
    norm_a: Vec<f32>,
    norm_b: Vec<f32>,
    missing: Vec<bool>,
}

/// The change between two years on a 10 m grid in the layers' UTM zone.
///
/// The grid must use `RESOLUTION` and the zone the index was read for.
/// `inside` is the boundary burned onto the grid (1 inside); pixels outside
/// it are not read. Bands are read one at a time for both years, so memory
/// holds three numbers per grid pixel, not 128.
pub async fn change(
    client: &reqwest::Client,
    index: &[IndexTile],
    year_a: u16,
    year_b: u16,
    grid: &TargetGrid,
    inside: Option<&[u8]>,
    traffic: &Traffic,
    progress: &dyn Fn(&str, f64),
) -> Result<ChangeResult, String> {
    for y in [year_a, year_b] {
        if y < YEARS.0 || y > YEARS.1 {
            return Err(format!("Embeddings are published for {} to {}; {y} is outside that.", YEARS.0, YEARS.1));
        }
    }
    let n = (grid.width * grid.height) as usize;
    let bbox = crate::grid::grid_bbox(grid);
    let mut sums = Sums { dot: vec![0.0; n], norm_a: vec![0.0; n], norm_b: vec![0.0; n], missing: vec![false; n] };
    let mut covered = vec![false; n];

    // The two years' files share their bounds, so they are paired by them.
    let files_a = files_for(index, year_a, bbox);
    if files_a.is_empty() {
        return Err(format!("No {year_a} embedding file covers this boundary."));
    }
    let mut files = 0;
    let pairs = files_a.len();
    for (k, fa) in files_a.into_iter().enumerate() {
        let Some(fb) = files_for(index, year_b, bbox).into_iter().find(|t| t.bbox == fa.bbox) else {
            return Err(format!("No {year_b} embedding file matches the {year_a} file {}.", fa.path));
        };
        let (url_a, url_b) = (format!("{AEF_BASE}/{}", fa.path), format!("{AEF_BASE}/{}", fb.path));
        let (cog_a, cog_b) = futures::try_join!(cog::open(client, &url_a, traffic), cog::open(client, &url_b, traffic))?;
        files += 2;
        let report = |band: usize| {
            progress(&format!("Reading band {} of {BANDS} for both years", band), (k as f64 + band as f64 / BANDS as f64) / pairs as f64)
        };
        add_file_pair(client, &cog_a, &cog_b, grid, inside, &mut sums, &mut covered, traffic, &report).await?;
    }

    let mut out = vec![f32::NAN; n];
    for i in 0..n {
        let keep = covered[i] && !sums.missing[i] && inside.is_none_or(|m| m[i] == 1);
        let denom = (sums.norm_a[i] * sums.norm_b[i]).sqrt();
        if keep && denom > 0.0 {
            out[i] = 1.0 - (sums.dot[i] / denom).clamp(-1.0, 1.0);
        }
    }
    Ok(ChangeResult { year_a, year_b, change: out, files, requests: traffic.requests(), bytes: traffic.bytes() })
}

/// For each grid pixel inside a pair of files: the file pixel it falls in,
/// as (grid index, tile number, position in the tile).
fn pixel_map(c: &cog::Cog, grid: &TargetGrid, inside: Option<&[u8]>) -> Vec<(usize, usize, usize)> {
    let l = &c.levels[0];
    let (tw, th) = (l.tile_width as i64, l.tile_height as i64);
    let across = l.tiles_across() as i64;
    let mut out = Vec::new();
    for row in 0..grid.height as usize {
        let cy = grid.origin_y - (row as f64 + 0.5) * grid.resolution;
        let iy = if c.rows_run_north { (cy - c.origin_y) / l.resolution } else { (c.origin_y - cy) / l.resolution };
        let iy = iy.floor() as i64;
        if iy < 0 || iy >= l.height as i64 {
            continue;
        }
        for col in 0..grid.width as usize {
            let g = row * grid.width as usize + col;
            if inside.is_some_and(|m| m[g] != 1) {
                continue;
            }
            let ix = ((grid.origin_x + (col as f64 + 0.5) * grid.resolution - c.origin_x) / l.resolution).floor() as i64;
            if ix < 0 || ix >= l.width as i64 {
                continue;
            }
            let tile = ((iy / th) * across + ix / tw) as usize;
            out.push((g, tile, ((iy % th) * tw + ix % tw) as usize));
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
async fn add_file_pair(
    client: &reqwest::Client,
    a: &cog::Cog,
    b: &cog::Cog,
    grid: &TargetGrid,
    inside: Option<&[u8]>,
    sums: &mut Sums,
    covered: &mut [bool],
    traffic: &Traffic,
    report: &dyn Fn(usize),
) -> Result<(), String> {
    for c in [a, b] {
        let l = &c.levels[0];
        if l.bands as usize != BANDS || (l.resolution - RESOLUTION).abs() > 1e-6 {
            return Err(format!("{} is not a 64-band 10 m embedding file", cog::short(&c.url)));
        }
    }
    let pixels = pixel_map(a, grid, inside);
    if pixels.is_empty() {
        return Ok(());
    }
    for &(g, _, _) in &pixels {
        covered[g] = true;
    }
    let mut tiles: Vec<usize> = pixels.iter().map(|p| p.1).collect();
    tiles.sort_unstable();
    tiles.dedup();

    // One job per band: that band's tiles from both years, decoded.
    let jobs = (0..BANDS).map(|band| {
        let tiles = &tiles;
        async move {
            let ids_a: Vec<usize> = tiles.iter().map(|&t| a.levels[0].band_tile(band, t)).collect();
            let ids_b: Vec<usize> = tiles.iter().map(|&t| b.levels[0].band_tile(band, t)).collect();
            let (raw_a, raw_b) = futures::try_join!(
                cog::fetch_tiles(client, a, 0, &ids_a, traffic),
                cog::fetch_tiles(client, b, 0, &ids_b, traffic)
            )?;
            let decode = |c: &cog::Cog, raw: Vec<(usize, Vec<u8>)>, ids: &[usize]| -> Result<HashMap<usize, Vec<i8>>, String> {
                let mut out = HashMap::new();
                for (id, bytes) in raw {
                    let tile = tiles[ids.iter().position(|&x| x == id).unwrap_or(0)];
                    out.insert(tile, cog::decode_tile_i8(c, 0, &bytes)?);
                }
                Ok(out)
            };
            Ok::<_, String>((decode(a, raw_a, &ids_a)?, decode(b, raw_b, &ids_b)?))
        }
    });
    let mut stream = stream::iter(jobs).buffer_unordered(CONCURRENCY);
    let mut done = 0;
    while let Some(result) = stream.next().await {
        let (ta, tb) = result?;
        done += 1;
        report(done);
        for &(g, tile, at) in &pixels {
            let (Some(va), Some(vb)) = (ta.get(&tile).and_then(|t| t.get(at)), tb.get(&tile).and_then(|t| t.get(at))) else {
                sums.missing[g] = true;
                continue;
            };
            let (x, y) = (dequantize(*va), dequantize(*vb));
            if x.is_nan() || y.is_nan() {
                sums.missing[g] = true;
                continue;
            }
            sums.dot[g] += x * y;
            sums.norm_a[g] += x * x;
            sums.norm_b[g] += y * y;
        }
    }
    Ok(())
}

/// The 10 m grid in the boundary's UTM zone, and the boundary burned onto
/// it (1 inside), or `None` for a box.
pub fn grid_for_aoi(aoi: &Aoi) -> Result<(TargetGrid, Option<Vec<u8>>), String> {
    let bounds = match aoi {
        Aoi::Rectangle { bbox } => [bbox[0].min(bbox[2]), bbox[1].min(bbox[3]), bbox[0].max(bbox[2]), bbox[1].max(bbox[3])],
        Aoi::Geojson { geometry } => rasterize::bounds_of(geometry).ok_or("The boundary holds no polygon.")?,
    };
    let epsg = grid::utm_epsg_for_lon_lat((bounds[0] + bounds[2]) / 2.0, (bounds[1] + bounds[3]) / 2.0);
    let target = grid::grid_for_bounds(epsg, bounds, RESOLUTION)?;
    let inside = match aoi {
        Aoi::Geojson { geometry } => rasterize::rasterize_aoi(geometry, &target)?,
        Aoi::Rectangle { .. } => None,
    };
    Ok((target, inside))
}

/// Scores are coloured from 0.05, clear, to `TOP` and above, dark red.
pub const TOP: f32 = 0.8;

/// Colour of one score on the map: pale yellow to orange to dark red, more
/// opaque as it rises, so unchanged ground shows the imagery underneath.
pub fn colour(score: f32) -> Option<[u8; 4]> {
    if score.is_nan() || score < 0.05 {
        return None;
    }
    let t = (score / TOP).clamp(0.0, 1.0);
    let stops = [[255.0, 237.0, 160.0], [253.0, 141.0, 60.0], [189.0, 0.0, 38.0]];
    let (a, b, f) = if t < 0.5 { (stops[0], stops[1], t * 2.0) } else { (stops[1], stops[2], t * 2.0 - 1.0) };
    let mix = |i: usize| (a[i] + (b[i] - a[i]) * f).round() as u8;
    Some([mix(0), mix(1), mix(2), (60.0 + 195.0 * t).round() as u8])
}

/// The change as a map image warped to longitude and latitude.
pub fn layer(grid: &TargetGrid, change: &[f32], year_a: u16, year_b: u16) -> Result<Layer, String> {
    let warp = render::build_warp(grid, 2048)?;
    let rgba = render::paint_with(&warp, |i| colour(change[i]));
    Ok(Layer {
        key: format!("embedding-{year_a}-{year_b}"),
        name: format!("Embedding change {year_a} to {year_b}"),
        bounds: warp.bounds,
        png: render::png(&rgba, warp.width, warp.height)?,
    })
}

/// Count of scored pixels and their 50th, 90th and 99th percentiles, for a
/// quick look at a run.
pub fn summary(change: &[f32]) -> Option<(usize, [f32; 3])> {
    let mut v: Vec<f32> = change.iter().copied().filter(|x| !x.is_nan()).collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
    Some((v.len(), [q(0.5), q(0.9), q(0.99)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dequantize_follows_the_publisher() {
        assert!(dequantize(-128).is_nan());
        assert_eq!(dequantize(0), 0.0);
        assert!((dequantize(127) - (127.0f32 / 127.5).powi(2)).abs() < 1e-6);
        assert!((dequantize(-64) + (64.0f32 / 127.5).powi(2)).abs() < 1e-6);
    }

    #[test]
    fn zone_names() {
        assert_eq!(zone_name(32610), "10N");
        assert_eq!(zone_name(32755), "55S");
    }

    #[test]
    fn index_reads() {
        let t = parse_index("year,path,west,south,east,north\n2024,2024/10N/x-0-0.tiff,1,2,3,4\n").unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].bbox, [1.0, 2.0, 3.0, 4.0]);
    }
}
