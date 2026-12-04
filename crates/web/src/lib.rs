//! The bridge between the web page and disturbance-core.
//!
//! WebAssembly is a compact program format that browsers run at close to
//! native speed. `wasm-pack` compiles this crate, and the core with it, into
//! `site/pkg/`, and the page's worker script calls the functions below.
//!
//! `run_check` runs one reporting period and keeps its analysis, the change
//! values of every pixel, under a key the page chooses. `reclassify` then
//! redraws that period's classes at new breaks in a fraction of a second,
//! with nothing downloaded again.
//!
//! Rust notes. `#[wasm_bindgen]` marks a function the page can call. The page
//! passes settings as JSON text and gets back JSON text plus the map images as
//! PNG bytes. `thread_local!` with `RefCell` is how a value is kept between
//! calls here, like a variable at the top of a Python module; the browser
//! runs this code on one thread, so nothing else can touch it at the same time.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};

use disturbance_core::defaults::{Breaks, DeltaId};
use disturbance_core::run::{self, Analysis, Layer, RunParams};
use js_sys::{Array, Function, Object, Reflect, Uint8Array};
use wasm_bindgen::prelude::*;

thread_local! {
    static KEPT: RefCell<HashMap<String, Analysis>> = RefCell::new(HashMap::new());
}

fn js_error(message: impl AsRef<str>) -> JsValue {
    JsValue::from_str(message.as_ref())
}

/// `{json, png}`, where `png` holds each layer's image in order.
fn reply(json: String, layers: &[Layer]) -> Result<JsValue, JsValue> {
    let out = Object::new();
    Reflect::set(&out, &"json".into(), &JsValue::from_str(&json))?;
    let images = Array::new();
    for layer in layers {
        images.push(&Uint8Array::from(layer.png.as_slice()));
    }
    Reflect::set(&out, &"png".into(), &images)?;
    Ok(out.into())
}

/// Run the check for one period. `params` is a JSON object in the shape of
/// `RunParams`; `key` names the analysis kept for `reclassify`.
#[wasm_bindgen]
pub async fn run_check(params: String, progress: Function, key: String) -> Result<JsValue, JsValue> {
    console_error_panic_hook::set_once();
    let params: RunParams = serde_json::from_str(&params).map_err(|e| js_error(format!("Settings not understood: {e}")))?;
    let client = reqwest::Client::new();
    let report = |message: &str, fraction: f64| {
        let _ = progress.call2(&JsValue::NULL, &JsValue::from_str(message), &JsValue::from_f64(fraction));
    };
    let (result, analysis) = run::run(&client, &params, &report).await.map_err(js_error)?;
    KEPT.with(|kept| kept.borrow_mut().insert(key, analysis));
    let json = serde_json::to_string(&result).map_err(|e| js_error(e.to_string()))?;
    reply(json, &result.layers)
}

/// Redraw a kept period at new breaks. `breaks` is a JSON object of breaks
/// by change, `{"dNDVI": {"low": 0.1, "moderate": 0.2, "high": 0.35}, ...}`.
#[wasm_bindgen]
pub fn reclassify(key: String, breaks: String, normalise: bool) -> Result<JsValue, JsValue> {
    let breaks: BTreeMap<DeltaId, Breaks> = serde_json::from_str(&breaks).map_err(|e| js_error(format!("Breaks not understood: {e}")))?;
    KEPT.with(|kept| {
        let kept = kept.borrow();
        let analysis = kept.get(&key).ok_or_else(|| js_error("That run is no longer held. Run the check again."))?;
        let classified = run::classify(analysis, &breaks, normalise).map_err(js_error)?;
        let json = serde_json::to_string(&classified).map_err(|e| js_error(e.to_string()))?;
        reply(json, &classified.layers)
    })
}

/// Let go of every kept analysis, before a new run replaces them.
#[wasm_bindgen]
pub fn forget_all() {
    KEPT.with(|kept| kept.borrow_mut().clear());
}

/// The AlphaEarth embedding change between two years. `aoi` is the boundary
/// as JSON, in the shape of `Aoi`; `index_base` is the address of the folder
/// of per-zone index files, ending in a slash. Replies `{json, png, tif}`:
/// a summary, the map image and a float GeoTIFF on the UTM grid.
#[wasm_bindgen]
pub async fn embedding_change(aoi: String, year_a: u16, year_b: u16, index_base: String, progress: Function) -> Result<JsValue, JsValue> {
    use disturbance_core::{cog::Traffic, embeddings, geotiff, run::Aoi};
    console_error_panic_hook::set_once();
    let aoi: Aoi = serde_json::from_str(&aoi).map_err(|e| js_error(format!("Boundary not understood: {e}")))?;
    let report = |message: &str, fraction: f64| {
        let _ = progress.call2(&JsValue::NULL, &JsValue::from_str(message), &JsValue::from_f64(fraction));
    };
    let (grid, inside) = embeddings::grid_for_aoi(&aoi).map_err(js_error)?;
    let zone = embeddings::zone_name(grid.epsg);
    report(&format!("Reading the file index for UTM zone {zone}"), 0.0);
    let client = reqwest::Client::new();
    let index_text = client
        .get(format!("{index_base}{zone}.csv"))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| js_error(format!("No embedding index for UTM zone {zone}: {e}")))?
        .text()
        .await
        .map_err(|e| js_error(e.to_string()))?;
    let index = embeddings::parse_index(&index_text).map_err(js_error)?;
    let traffic = Traffic::default();
    let result = embeddings::change(&client, &index, year_a, year_b, &grid, inside.as_deref(), &traffic, &report)
        .await
        .map_err(js_error)?;
    let layer = embeddings::layer(&grid, &result.change, year_a, year_b).map_err(js_error)?;
    let summary = embeddings::summary(&result.change);
    let json = serde_json::json!({
        "year_a": year_a,
        "year_b": year_b,
        "epsg": grid.epsg,
        "width": grid.width,
        "height": grid.height,
        "files": result.files,
        "requests": result.requests,
        "bytes": result.bytes,
        "pixels": summary.map(|s| s.0).unwrap_or(0),
        "percentiles": summary.map(|s| s.1.to_vec()).unwrap_or_default(),
        "layer": { "key": layer.key, "name": layer.name, "bounds": layer.bounds },
    });
    let out = reply(json.to_string(), std::slice::from_ref(&layer))?;
    let tif = geotiff::float_band(&grid, &result.change);
    Reflect::set(&out, &"tif".into(), &Uint8Array::from(tif.as_slice()))?;
    Ok(out)
}
