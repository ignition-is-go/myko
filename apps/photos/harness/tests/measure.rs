//! Federation measurements across real nodes over loopback Iroh, with the photo app's own types.
//!
//! `apps/photos/bench.sh [reps] [label]` runs this in release and appends a dated line to
//! `apps/photos/bench-results.jsonl`. Journals go wherever `TMPDIR` points.
// A quantile index is a rounded float in range of the samples.
#![allow(
    clippy::print_stdout,
    clippy::cast_precision_loss,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]

use std::{
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use Device::{GpuBox, HomeBox, Laptop, Phone};
use myko_node::WorkClaim;
use myko_photos_harness::{
    Blob, Device, Held, Mesh, PermissionRole, PhotoNode, WorkError, WorkPace,
    core::{AlbumId, PhotoId, PhotosInAlbum, SetCaption, ThumbnailsMissing, fake_image},
    sketch,
};

type Outcome<T> = Result<T, String>;

const PHOTO_BYTES: usize = 1024 * 1024;
const LARGE_BYTES: usize = 12 * 1024 * 1024;
/// Ten photos of this size make the 100 MiB the throughput row copies.
const THROUGHPUT_BYTES: usize = 10 * 1024 * 1024;
const PHOTO_SAMPLES: usize = 20;
const SMALL_SAMPLES: usize = 200;
const TEN: usize = 10;
const TAKEOVER_SAMPLES: usize = 5;
const STEP_IN: Duration = Duration::from_millis(500);
const WAIT: Duration = Duration::from_secs(120);
/// NOTE(ts): every latency below carries up to this much error from polling the far side.
const POLL: Duration = Duration::from_millis(1);

async fn until(what: &str, mut done: impl FnMut() -> Outcome<bool>) -> Outcome<Duration> {
    let start = Instant::now();
    loop {
        if done()? {
            return Ok(start.elapsed());
        }
        if start.elapsed() > WAIT {
            return Err(format!("timed out: {what}"));
        }
        tokio::time::sleep(POLL).await;
    }
}

async fn holds(node: &PhotoNode, blobs: &[Blob]) -> Outcome<bool> {
    for blob in blobs {
        if !matches!(
            node.blobs()
                .held(blob)
                .await
                .map_err(|error| error.to_string())?,
            Held::Complete { .. }
        ) {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn until_held(node: &PhotoNode, blobs: &[Blob]) -> Outcome<()> {
    let start = Instant::now();
    while !holds(node, blobs).await? {
        if start.elapsed() > WAIT {
            return Err("timed out: the watcher never held the bytes".to_owned());
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

fn seed(base: u64, index: usize) -> u64 {
    base.wrapping_add(u64::try_from(index).unwrap_or_default())
}

fn millis(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1000.0
}

fn quantile(values: &[f64], q: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let last = sorted.len().saturating_sub(1) as f64;
    let index = (last * q).round() as usize;
    sorted.get(index).copied().unwrap_or(f64::NAN)
}

/// The laptop holds album `bench` and the home box watches it.
async fn pair() -> Outcome<(Mesh, AlbumId)> {
    let mesh = Mesh::start(&[Laptop, HomeBox]).await?;
    let album = AlbumId::from("bench");
    mesh.get(Laptop)?.create_album(&album, "bench")?;
    mesh.share(Laptop, &album, HomeBox, PermissionRole::Viewer)?;
    mesh.link(HomeBox, Laptop)?;
    mesh.get(HomeBox)?.watch(&album)?;
    let albums = mesh.get(HomeBox)?.view(&PhotosInAlbum {
        album: album.clone(),
    })?;
    mesh.get(Laptop)?
        .add_photo(&album, &PhotoId::from("seed"), (4, 3), &fake_image(0, 16))
        .await?;
    until("the watcher holds the seed photo", || {
        Ok(albums.get_value(&Arc::from("seed")).is_some())
    })
    .await?;
    Ok((mesh, album))
}

/// Milliseconds from `AddPhoto` of a `len` byte original on the laptop to the original held whole
/// on the watcher, and to `AddPhoto` returning on the laptop.
async fn photo_latency(len: usize, samples: usize) -> Outcome<(Vec<f64>, Vec<f64>)> {
    let (mesh, album) = pair().await?;
    let (mut arrived, mut commits) = (Vec::new(), Vec::new());
    let mut first = None;
    for index in 0..samples {
        let photo = PhotoId::from(format!("l{len}-{index}"));
        let original = fake_image(seed(1000, index), len);
        let started = Instant::now();
        let blob = mesh
            .get(Laptop)?
            .add_photo(&album, &photo, (4, 3), &original)
            .await?;
        commits.push(millis(started.elapsed()));
        until_held(mesh.get(HomeBox)?, std::slice::from_ref(&blob)).await?;
        arrived.push(millis(started.elapsed()));
        first.get_or_insert((photo, original));
    }
    if let Some((photo, original)) = first
        && mesh.get(HomeBox)?.original(&photo)? != Some(original)
    {
        return Err(
            "the watcher's copy of the first photo is not the bytes that were added".into(),
        );
    }
    mesh.shutdown().await?;
    Ok((arrived, commits))
}

/// MiB per second from adding ten 10 MiB photos on the laptop to the watcher holding them all.
async fn throughput() -> Outcome<f64> {
    let (mesh, album) = pair().await?;
    let originals: Vec<Vec<u8>> = (0..10)
        .map(|index| fake_image(seed(7000, index), THROUGHPUT_BYTES))
        .collect();
    let started = Instant::now();
    let mut blobs = Vec::new();
    for (index, original) in originals.iter().enumerate() {
        blobs.push(
            mesh.get(Laptop)?
                .add_photo(
                    &album,
                    &PhotoId::from(format!("x{index}")),
                    (4, 3),
                    original,
                )
                .await?,
        );
    }
    until_held(mesh.get(HomeBox)?, &blobs).await?;
    let took = started.elapsed().as_secs_f64();
    mesh.shutdown().await?;
    Ok((THROUGHPUT_BYTES * 10) as f64 / (1024.0 * 1024.0) / took)
}

/// Milliseconds from `SetCaption` on the laptop to the watcher's view row showing it.
async fn caption_latency() -> Outcome<Vec<f64>> {
    let (mesh, album) = pair().await?;
    let rows = mesh.get(HomeBox)?.view(&PhotosInAlbum {
        album: album.clone(),
    })?;
    let seed = PhotoId::from("seed");
    let mut samples = Vec::new();
    for index in 0..SMALL_SAMPLES {
        let text = format!("caption {index}");
        let started = Instant::now();
        mesh.get(Laptop)?.run(SetCaption {
            photo: seed.clone(),
            caption: text.clone(),
        })?;
        until("the caption never reached the watcher", || {
            Ok(rows
                .get_value(&Arc::from("seed"))
                .is_some_and(|row| row.caption == text))
        })
        .await?;
        samples.push(millis(started.elapsed()));
    }
    mesh.shutdown().await?;
    Ok(samples)
}

fn pace() -> WorkPace {
    WorkPace {
        parallel: std::num::NonZeroUsize::MIN,
        ..WorkPace::every(STEP_IN)
    }
}

/// Seconds from the first of ten 1 MiB photos added on the laptop to every node of three holding
/// every original and every thumbnail, made by work on the GPU box.
async fn ten_photos() -> Outcome<f64> {
    let circle = [Laptop, GpuBox, HomeBox];
    let mesh = Mesh::household(&circle).await?;
    let album = AlbumId::from("bench");
    mesh.get(Laptop)?.create_album(&album, "bench")?;
    mesh.gather(Laptop, &album, &circle)?;
    for (device, cost) in [(GpuBox, 1), (HomeBox, 2)] {
        mesh.get(device)?.offer_thumbnails(&album, cost)?;
        mesh.get(device)?
            .make_thumbnails(pace(), |photo, _| Ok(sketch(photo)))?;
    }
    let missing = circle
        .iter()
        .map(|&device| mesh.get(device)?.view(&ThumbnailsMissing {}))
        .collect::<Outcome<Vec<_>>>()?;
    let started = Instant::now();
    let mut originals = Vec::new();
    for index in 0..TEN {
        originals.push(
            mesh.get(Laptop)?
                .add_photo(
                    &album,
                    &PhotoId::from(format!("t{index}")),
                    (4, 3),
                    &fake_image(seed(5000, index), PHOTO_BYTES),
                )
                .await?,
        );
    }
    let written = started.elapsed();
    for &device in &circle {
        until_held(mesh.get(device)?, &originals).await?;
    }
    until("the ten thumbnails never settled everywhere", || {
        Ok(circle.iter().zip(&missing).all(|(&device, missing)| {
            missing.snapshot().is_empty()
                && (0..TEN).all(|index| {
                    mesh.get(device)
                        .and_then(|node| node.thumbnail(&PhotoId::from(format!("t{index}"))))
                        .is_ok_and(|thumbnail| thumbnail.is_some())
                })
        }))
    })
    .await?;
    let took = started.elapsed();
    println!(
        "  ten photos: laptop wrote them in {:.0} ms, all three held originals and thumbnails at {:.0} ms",
        millis(written),
        millis(took)
    );
    mesh.shutdown().await?;
    Ok(took.as_secs_f64())
}

/// Milliseconds from the claimer being killed to the third node holding the thumbnail the next in
/// line made, and how long the kill itself took.
async fn takeover() -> Outcome<(f64, f64)> {
    let circle = [Phone, GpuBox, Laptop];
    let mut mesh = Mesh::household(&circle).await?;
    let album = AlbumId::from("bench");
    mesh.get(Laptop)?.create_album(&album, "bench")?;
    mesh.gather(Laptop, &album, &circle)?;
    for (device, cost) in [(Phone, 1), (GpuBox, 2), (Laptop, 3)] {
        mesh.get(device)?.offer_thumbnails(&album, cost)?;
    }
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    mesh.get(Phone)?.make_thumbnails(pace(), move |_, _| {
        let _released = held.lock().map(|held| held.recv());
        Err(WorkError::new("killed"))
    })?;
    for device in [GpuBox, Laptop] {
        mesh.get(device)?
            .make_thumbnails(pace(), |photo, _| Ok(sketch(photo)))?;
    }
    until("every node holds every offer", || {
        circle.iter().try_fold(true, |all, &device| {
            Ok(all
                && mesh
                    .get(device)?
                    .node
                    .node()
                    .entities::<myko_node::WorkOffer>()
                    .map_err(|error| error.to_string())?
                    .items_snapshot()
                    .len()
                    == 3)
        })
    })
    .await?;
    let photo = PhotoId::from("p");
    mesh.get(GpuBox)?
        .add_photo(&album, &photo, (4, 3), &fake_image(7, PHOTO_BYTES))
        .await?;
    let phone = mesh.get(Phone)?.node_id();
    until("the third node never saw the phone's claim", || {
        Ok(mesh
            .get(Laptop)?
            .node
            .node()
            .entities::<WorkClaim>()
            .map_err(|error| error.to_string())?
            .items_snapshot()
            .iter()
            .any(|claim| claim.node == phone))
    })
    .await?;
    let missing = mesh.get(Laptop)?.view(&ThumbnailsMissing {})?;
    let killed = Instant::now();
    mesh.stop(Phone).await?;
    let kill = killed.elapsed();
    drop(release);
    until("the third node never held the thumbnail", || {
        Ok(missing.snapshot().is_empty())
    })
    .await?;
    let took = killed.elapsed();
    mesh.shutdown().await?;
    Ok((millis(took), millis(kill)))
}

struct Row {
    name: String,
    unit: &'static str,
    runs: Vec<f64>,
}

fn push(rows: &mut Vec<Row>, name: &str, unit: &'static str, value: f64) {
    match rows.iter_mut().find(|row| row.name == name) {
        Some(row) => row.runs.push(value),
        None => rows.push(Row {
            name: name.to_owned(),
            unit,
            runs: vec![value],
        }),
    }
}

fn setting(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(default)
}

/// `cargo test --release -p myko-photos-harness --test measure -- --ignored --nocapture`
///
/// `PHOTOS_BENCH_REPS` sets the repetitions (default 3); `PHOTOS_BENCH_OUT` names a file for the
/// rows as JSON.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement, not a check"]
async fn measure_photos_between_nodes() -> Outcome<()> {
    let reps = setting("PHOTOS_BENCH_REPS", 3);
    let started = Instant::now();
    let mut rows = Vec::new();
    for rep in 0..reps {
        println!("rep {}/{reps}", rep + 1);
        let small = caption_latency().await?;
        push(&mut rows, "latency small p50", "ms", quantile(&small, 0.5));
        push(&mut rows, "latency small p95", "ms", quantile(&small, 0.95));
        for (len, samples, name) in [
            (PHOTO_BYTES, PHOTO_SAMPLES, "1MiB"),
            (LARGE_BYTES, PHOTO_SAMPLES / 4, "12MiB"),
        ] {
            let (arrived, commits) = photo_latency(len, samples).await?;
            push(
                &mut rows,
                &format!("{name} photo: AddPhoto returned on the writer p50"),
                "ms",
                quantile(&commits, 0.5),
            );
            push(
                &mut rows,
                &format!("latency {name} photo, original held on the watcher p50"),
                "ms",
                quantile(&arrived, 0.5),
            );
            push(
                &mut rows,
                &format!("latency {name} photo, original held on the watcher p95"),
                "ms",
                quantile(&arrived, 0.95),
            );
        }
        push(
            &mut rows,
            "100MiB of photos between two nodes",
            "MiB/s",
            throughput().await?,
        );
        push(
            &mut rows,
            "ten 1MiB photos with thumbnails, 3 nodes",
            "s",
            ten_photos().await?,
        );
        for _ in 0..TAKEOVER_SAMPLES {
            let (took, kill) = takeover().await?;
            push(
                &mut rows,
                "takeover: claimer killed -> result on third node",
                "ms",
                took,
            );
            push(&mut rows, "takeover: shutting the claimer down", "ms", kill);
        }
    }
    println!(
        "{:<50} {:>9} {:>9} {:>9}  unit  (reps={reps}, step_in={STEP_IN:?})",
        "measure", "median", "min", "max"
    );
    for row in &rows {
        println!(
            "{:<50} {:>9.2} {:>9.2} {:>9.2}  {} n={}",
            row.name,
            quantile(&row.runs, 0.5),
            quantile(&row.runs, 0.0),
            quantile(&row.runs, 1.0),
            row.unit,
            row.runs.len()
        );
    }
    if let Ok(out) = std::env::var("PHOTOS_BENCH_OUT") {
        let json = serde_json::json!({
            "reps": reps,
            "seconds": started.elapsed().as_secs_f64(),
            "step_in_ms": millis(STEP_IN),
            "rows": rows.iter().map(|row| serde_json::json!({
                "name": row.name,
                "unit": row.unit,
                "median": quantile(&row.runs, 0.5),
                "min": quantile(&row.runs, 0.0),
                "max": quantile(&row.runs, 1.0),
                "runs": row.runs,
            })).collect::<Vec<_>>(),
        });
        std::fs::write(&out, json.to_string()).map_err(|error| error.to_string())?;
    }
    Ok(())
}
