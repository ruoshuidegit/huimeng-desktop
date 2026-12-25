//! 将参考片与实导成片按展示顺序对齐。只保留中央画面的亮度指纹和时码，
//! 对插入、缺失和覆盖分别给出两条时间线上的半开区间。
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Stdio;

use super::ffmpeg::{make_command, FfmpegTools};
use super::model::EditorError;
use super::shot_qc::{FramePatch, Issue, Shot, VideoScan};

// 同一解码帧按原有两组比例分别缩放、裁边，上下拼接写到同一条管道。
// 上部用于逐帧损伤定位，下部用于音画偏移的双向匹配，两者共享原始 PTS。
const WIDTH: usize = 56;
const SIZE: usize = WIDTH * 24;
const SYNC_WIDTH: usize = 36;
const SYNC_HEIGHT: usize = 18;
pub(super) const SYNC_PIXELS: usize = SYNC_WIDTH * SYNC_HEIGHT;
const FILTER: &str = concat!(
    "settb=AVTB,split=2[scan][sync];",
    "[scan]scale=64:36:flags=area,format=gray,crop=56:24:4:3[upper];",
    "[sync]scale=40:26:flags=area,format=gray,crop=36:18:2:2,pad=56:18:0:0[lower];",
    "[upper][lower]vstack=inputs=2,settb=AVTB,showinfo=checksum=0",
);

type Image = [u8; SIZE];
pub(super) struct Film {
    frames: Vec<Image>,
    pts: Vec<i64>,
    sync: Vec<u8>,
}

impl Film {
    pub(super) fn sync_window(&self, begin_us: i64, end_us: i64) -> (&[i64], &[u8]) {
        let first = self.pts.partition_point(|&t| t < begin_us);
        let end = self.pts.partition_point(|&t| t < end_us);
        (
            &self.pts[first..end],
            &self.sync[first * SYNC_PIXELS..end * SYNC_PIXELS],
        )
    }
}

pub(super) struct PicturePair {
    pub reference: Film,
    pub candidate: Film,
}

fn fingerprints(mut reader: impl Read) -> std::io::Result<(Vec<Image>, Vec<u8>)> {
    let mut frames = Vec::new();
    let mut sync = Vec::new();
    let mut upper = [0; SIZE];
    let mut lower = [0; WIDTH * SYNC_HEIGHT];
    while reader.read(&mut upper[..1])? != 0 {
        reader.read_exact(&mut upper[1..])?;
        reader.read_exact(&mut lower)?;
        frames.push(upper);
        for row in lower.chunks_exact(WIDTH) {
            sync.extend_from_slice(&row[..SYNC_WIDTH]);
        }
    }
    Ok((frames, sync))
}

fn invalid(message: &str) -> EditorError {
    EditorError::new("PICTURE_SCAN_FAILED", 422, message)
}

fn decode(tools: &FfmpegTools, path: &Path) -> Result<Film, EditorError> {
    let mut child = make_command(&tools.ffmpeg_bin)
        .args([
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-loglevel",
            "info",
            "-xerror",
            "-protocol_whitelist",
            "file,pipe",
            "-threads",
            "2",
            "-filter_threads",
            "1",
            "-copyts",
            "-i",
        ])
        .arg(dunce::simplified(path))
        .args([
            "-map",
            "0:V:0",
            "-an",
            "-vf",
            FILTER,
            "-fps_mode",
            "passthrough",
            "-threads",
            "1",
            "-f",
            "rawvideo",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| EditorError::io_error("无法启动逐帧画面检测"))?;
    let stderr = child.stderr.take().unwrap();
    let clock = std::thread::spawn(move || -> std::io::Result<Vec<i64>> {
        let mut result = Vec::new();
        let mut reader = BufReader::new(stderr);
        let mut row = Vec::new();
        while reader.read_until(b'\n', &mut row)? > 0 {
            let line = String::from_utf8_lossy(&row);
            if line.contains("Parsed_showinfo_") {
                if let Some(t) = line
                    .split_once(" pts:")
                    .and_then(|(_, tail)| tail.split_whitespace().next())
                    .and_then(|v| v.parse().ok())
                {
                    result.push(t);
                }
            }
            row.clear();
        }
        Ok(result)
    });
    let data = fingerprints(BufReader::new(child.stdout.take().unwrap()));
    let status = child.wait();
    let pts = clock
        .join()
        .map_err(|_| invalid("画面时码检测中断"))?
        .map_err(|_| invalid("无法读取视频帧时钟"))?;
    let (frames, sync) = data.map_err(|_| invalid("画面指纹数据不完整，无法核验"))?;
    if !status.is_ok_and(|s| s.success())
        || frames.is_empty()
        || pts.len() != frames.len()
        || pts.windows(2).any(|pair| pair[1] <= pair[0])
    {
        return Err(invalid("成片解码不完整或帧时间戳无效，请核对素材"));
    }
    Ok(Film { frames, pts, sync })
}

fn difference(a: &Image, b: &Image) -> f64 {
    let sum: u32 = a.iter().zip(b).map(|(&x, &y)| x.abs_diff(y) as u32).sum();
    sum as f64 / SIZE as f64
}

// 两次编码的亮度基准可能相差几个色阶。若直接累加，暗场中的小偏差会
// 逐帧积累成插入或丢失。仅在跨版本匹配时补偿有界的整体亮度偏差。
fn match_cost(a: &Image, b: &Image) -> f64 {
    let total: i32 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| i32::from(x) - i32::from(y))
        .sum();
    let shift = (total as f64 / SIZE as f64).round().clamp(-4., 4.) as i16;
    if shift == 0 {
        return difference(a, b);
    }
    let error: u32 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| u32::from((i16::from(x) - i16::from(y) - shift).unsigned_abs()))
        .sum();
    error as f64 / SIZE as f64
}

fn correlation(a: &Image, b: &Image) -> f64 {
    let (mut x, mut y, mut xx, mut xy, mut yy) = (0., 0., 0., 0., 0.);
    for (&i, &j) in a.iter().zip(b) {
        let (u, v) = (i as f64, j as f64);
        x += u;
        y += v;
        xx += u * u;
        xy += u * v;
        yy += v * v;
    }
    let n = SIZE as f64;
    let norm = ((xx - x * x / n).max(0.) * (yy - y * y / n).max(0.)).sqrt();
    if norm < n {
        0.
    } else {
        (xy - x * y / n) / norm
    }
}

fn cuts(images: &[Image]) -> Vec<usize> {
    let mut ds = vec![0.];
    ds.extend(images.windows(2).map(|p| difference(&p[0], &p[1])));
    (1..images.len())
        .filter(|&i| {
            let jump = ds[i];
            if jump < 6. {
                return false;
            }
            let mut count = 0;
            let mut movement = 0.;
            for j in i.saturating_sub(2).max(1)..=(i + 2).min(images.len() - 1) {
                if i == j {
                    continue;
                }
                if j.abs_diff(i) == 1 && ds[j] > jump {
                    return false;
                }
                movement += ds[j];
                count += 1;
            }
            let peak = jump / (1. + movement / count.max(1) as f64);
            if peak < 1.55 {
                return false;
            }
            let (a, b) = (&images[i - 1], &images[i]);
            for gap in 1..=2 {
                if (i > gap && difference(&images[i - gap - 1], b) < jump * 0.4)
                    || (i + gap < images.len() && difference(a, &images[i + gap]) < jump * 0.4)
                {
                    return false;
                }
            }
            let corr = correlation(a, b);
            let mut bins = [0i32; 16];
            for (&x, &y) in a.iter().zip(b) {
                bins[(x >> 4) as usize] += 1;
                bins[(y >> 4) as usize] -= 1;
            }
            let color =
                bins.iter().map(|v| v.unsigned_abs()).sum::<u32>() as f64 / (SIZE * 2) as f64;
            corr < 0.92
                && (peak > 3.5
                    || (peak > 2.0 && (color > 0.13 || corr < 0.35))
                    || (color > 0.16 && corr.abs() < 0.25))
        })
        .collect()
}

fn segments(reference: &[Image], fps: f64, shots: &mut Vec<Shot>) -> Result<(), EditorError> {
    let n = reference.len();
    if shots.is_empty() {
        let mut first = 0;
        for end in cuts(reference).into_iter().chain([n]) {
            shots.push(Shot::new(shots.len() + 1, first, end, fps));
            first = end;
        }
    } else {
        let last = shots.last_mut().unwrap();
        if last.end_frame.abs_diff(n) > 1 || last.start_frame >= n {
            return Err(invalid("参考片长度与工程分镜不一致"));
        }
        last.end_frame = n;
        last.end_ms = (n as f64 * 1000. / fps).round() as u64;
        if shots[0].start_frame != 0
            || shots.iter().any(|s| s.start_frame >= s.end_frame)
            || shots.windows(2).any(|p| p[0].end_frame != p[1].start_frame)
        {
            return Err(invalid("工程分镜缺失或重叠，无法按帧核验"));
        }
    }
    Ok(())
}

/// 对整帧的插入和丢失采用带状序列对齐。每个候选只保留一个回溯方向。
fn align(a: &[Image], b: &[Image]) -> Vec<Option<usize>> {
    let diagonal = || (0..a.len()).map(Some).collect();
    // 同帧数也可能前段插入、后段缺失。一处覆盖或轻微压缩差异不需要重排全片。
    if a.len() == b.len()
        && a.iter()
            .zip(b)
            .filter(|&(u, v)| match_cost(u, v) > 2.0)
            .take(2)
            .count()
            < 2
    {
        return diagonal();
    }
    let band = a.len().abs_diff(b.len()) + 3;
    let width = 2 * band + 1;
    let mut trace = vec![0u8; width * (a.len() + 1)];
    let mut previous = vec![f64::INFINITY; width];
    let mut next = previous.clone();
    const GAP: f64 = 3.5;
    for i in 0..=a.len() {
        next.fill(f64::INFINITY);
        for j in i.saturating_sub(band)..=(i + band).min(b.len()) {
            let k = j + band - i;
            let mut cost = if i == 0 && j == 0 {
                0.
            } else if i > 0 && j > 0 {
                previous[k] + match_cost(&a[i - 1], &b[j - 1]).min(6.)
            } else {
                f64::INFINITY
            };
            let mut step = 0;
            if i > 0 && k + 1 < width && previous[k + 1] + GAP < cost {
                step = 1;
                cost = previous[k + 1] + GAP;
            }
            if j > 0 && k > 0 && next[k - 1] + GAP < cost {
                step = 2;
                cost = next[k - 1] + GAP;
            }
            next[k] = cost;
            trace[i * width + k] = step;
        }
        std::mem::swap(&mut previous, &mut next);
    }
    let (mut i, mut j) = (a.len(), b.len());
    let mut map = vec![None; a.len()];
    while i > 0 || j > 0 {
        match trace[i * width + j + band - i] {
            1 => i -= 1,
            2 => j -= 1,
            _ => {
                i -= 1;
                j -= 1;
                map[i] = Some(j);
            }
        }
    }
    // 同帧数时，仅接受有相邻重复作为直接证据的多处错位。连续的
    // 取帧策略差异不能被误判为一连串独立的插入和缺失。
    if a.len() == b.len() {
        let mut cursor = 0;
        let mut edits = 0;
        for next in map.iter().flatten().copied().chain([b.len()]) {
            for k in cursor..next {
                edits += 1;
                if edits > 8
                    || !nearby(b.len(), k, 1).any(|l| k != l && difference(&b[k], &b[l]) < 0.60)
                {
                    return diagonal();
                }
            }
            cursor = next + 1;
        }
    }
    map
}

fn nearby(n: usize, i: usize, r: usize) -> std::ops::Range<usize> {
    i.saturating_sub(r)..n.min(i + r + 1)
}

/// 只在原来确有动作的像素上验证邻帧替代，防止正常的静画、淡入淡出和
/// 慢动作中相似的相邻画面被误认成重帧。
fn copied(planned: &Image, other: &Image, actual: &Image, neighbor: &Image) -> bool {
    let (mut n, mut motion, mut wrong, mut right, mut repeat) = (0u32, 0u32, 0u32, 0u32, 0u32);
    for i in 0..SIZE {
        let d = planned[i].abs_diff(other[i]);
        if d < 10 {
            continue;
        }
        n += 1;
        motion += d as u32;
        wrong += actual[i].abs_diff(planned[i]) as u32;
        right += actual[i].abs_diff(other[i]) as u32;
        repeat += actual[i].abs_diff(neighbor[i]) as u32;
    }
    n >= 10
        && right < 6 * n
        && right * 3 < wrong
        && repeat * 4 < motion
        && repeat < 4 * n
        && difference(actual, neighbor) < 0.60
}

/// 在切点前后验证跨镜混合。只在两镜有足够差异的位置拟合 actual=A+w*(B-A)，
/// 再要求残差显著下降。亮度微调或压缩波动不能单凭高帧差触发修复。
fn mixed(intended: &Image, opposite: &Image, actual: &Image) -> bool {
    let (mut n, mut xy, mut xx, mut yy) = (0, 0., 0., 0.);
    for k in 0..SIZE {
        let x = opposite[k] as f64 - intended[k] as f64;
        if x.abs() < 14. {
            continue;
        }
        let y = actual[k] as f64 - intended[k] as f64;
        n += 1;
        xy += x * y;
        xx += x * x;
        yy += y * y;
    }
    if n < SIZE / 16 || yy < 9. * n as f64 {
        return false;
    }
    let alpha = xy / xx;
    (0.10..=0.90).contains(&alpha) && xy * xy > 0.74 * xx * yy && yy - xy * alpha < n as f64 * 36.
}

fn at_ms(frame: usize, fps: f64) -> u64 {
    (1000. * frame as f64 / fps).round() as u64
}

fn block(scan: &mut VideoScan, kind: &str, first: usize, end: usize, fps: f64, why: &str) {
    scan.compatible = false;
    scan.patches.clear();
    for i in &mut scan.issues {
        i.repairable = false
    }
    scan.issues.push(Issue::new(
        kind,
        at_ms(first, fps),
        at_ms(end, fps),
        why,
        false,
    ));
}

fn push_patch(scan: &mut VideoScan, p: FramePatch, kind: &str, fps: f64, why: &str) {
    let first = p.source_start.min(scan.reference_frames - 1);
    scan.issues.push(Issue::new(
        kind,
        at_ms(first, fps),
        at_ms(p.source_end.max(first + 1), fps),
        why,
        true,
    ));
    scan.patches.push(p);
}

fn gaps(scan: &mut VideoScan, a: &[Image], b: &[Image], map: &[Option<usize>], fps: f64) {
    let (mut ii, mut jj) = (0, 0);
    for (i, j) in map
        .iter()
        .enumerate()
        .filter_map(|(i, x)| x.map(|j| (i, j)))
        .chain([(a.len(), b.len())])
    {
        if i > ii || j > jj {
            let p = FramePatch {
                start: jj,
                end: j,
                source_start: ii,
                source_end: i,
            };
            if i > ii && j == jj {
                let effect = if scan.timed_gaps {
                    "原展示时钟保留了缺口"
                } else if i == a.len() {
                    "画面提前结束"
                } else {
                    "后续画面提前"
                };
                push_patch(
                    scan,
                    p,
                    "dropped_frame",
                    fps,
                    &format!(
                        "成片缺少参考片第 {} 帧起的 {} 帧，{effect}。",
                        ii + 1,
                        i - ii
                    ),
                );
            } else if j > jj
                && i == ii
                && (jj..j).all(|k| {
                    (jj > 0 && difference(&b[k], &b[jj - 1]) < 2.5)
                        || (j < b.len() && difference(&b[k], &b[j]) < 2.5)
                })
            {
                push_patch(
                    scan,
                    p,
                    "duplicate_frame",
                    fps,
                    &format!("成片第 {} 帧起多出 {} 个重复帧。", jj + 1, j - jj),
                );
            } else {
                block(
                    scan,
                    "video_mismatch",
                    ii.min(a.len() - 1),
                    i.max(ii + 1),
                    fps,
                    "成片含无法对应的新增画面，不能推断为重帧。",
                );
                return;
            }
        }
        ii = i + 1;
        jj = j + 1;
    }
}

fn aligned_clock(film: &Film, fps: f64) -> bool {
    let first = film.pts[0];
    film.pts
        .iter()
        .enumerate()
        .all(|(i, &t)| ((t as f64 - first as f64) * fps / 1e6 - i as f64).abs() < 0.10)
}

// 连续多帧被同一幅画面覆盖时，要找到这一串中实际对应的原帧。
fn overwritten(
    a: &[Image],
    b: &[Image],
    map: &[Option<usize>],
    aligned: &[f64],
    i: usize,
    j: usize,
) -> bool {
    let (mut start, mut end) = (i, i);
    let same = |k: usize| {
        map[k].is_some_and(|l| l.abs_diff(j) == k.abs_diff(i) && difference(&b[j], &b[l]) < 0.6)
    };
    while start > 0 && i - start < 16 && same(start - 1) {
        start -= 1
    }
    while end + 1 < a.len() && end - i < 16 && same(end + 1) {
        end += 1
    }
    if start == end {
        return false;
    }
    let support = |k: usize| map[k].is_none() || aligned[k] < 2.5;
    if !(start.saturating_sub(2)..start).all(support)
        || !(end + 1..(end + 3).min(a.len())).all(support)
    {
        return false;
    }
    (start..=end).any(|k| {
        k != i && aligned[k] < 2.5 && map[k].is_some_and(|l| copied(&a[i], &a[k], &b[j], &b[l]))
    })
}

fn inspect_decoded(
    reference: &Film,
    video: &Film,
    fps: f64,
    shots: &mut Vec<Shot>,
) -> Result<VideoScan, EditorError> {
    let a = &reference.frames;
    let b = &video.frames;
    segments(a, fps, shots)?;
    let mut scan = VideoScan {
        frames: b.len(),
        reference_frames: a.len(),
        compatible: true,
        ..Default::default()
    };
    let same_clock = a.len() == b.len()
        && reference.pts.iter().zip(&video.pts).all(|(&x, &y)| {
            let delta = (x as f64 - reference.pts[0] as f64) - (y as f64 - video.pts[0] as f64);
            (delta * fps / 1e6).abs() < 0.1
        });
    if a.len().abs_diff(b.len()) > 16 {
        block(
            &mut scan,
            "video_mismatch",
            0,
            a.len(),
            fps,
            "帧数或画面时钟不兼容，请核对成片版本、帧率和剪辑范围。",
        );
        return Ok(scan);
    }
    let map = align(a, b);
    let regular = aligned_clock(reference, fps);
    // 某些导出会留住缺帧原有的时间空洞。只有全部保留画面在补帧后
    // 都精确回到参考时钟，才允许平均帧率因缺帧而变化。
    scan.timed_gaps = regular
        && a.len() > b.len()
        && !aligned_clock(video, fps)
        && map.iter().flatten().count() == b.len()
        && map.iter().enumerate().all(|(i, q)| {
            q.is_none_or(|j| {
                ((video.pts[j] as f64 - video.pts[0] as f64) * fps / 1e6 - i as f64).abs() < 0.025
            })
        });
    if !same_clock && !scan.timed_gaps && (!regular || !aligned_clock(video, fps)) {
        block(
            &mut scan,
            "video_mismatch",
            0,
            a.len(),
            fps,
            "画面展示时钟不一致，无法安全按帧修补。",
        );
        return Ok(scan);
    }
    gaps(&mut scan, a, b, &map, fps);
    if !scan.compatible {
        return Ok(scan);
    }
    let aligned: Vec<_> = map
        .iter()
        .enumerate()
        .map(|(i, j)| j.map_or(f64::INFINITY, |v| match_cost(&a[i], &b[v])))
        .collect();
    // 保留原展示时间戳的丢帧只留下空洞，不能把后续帧序号变化当作时钟提前。
    let delay = |i: usize, j: usize| {
        let x = reference.pts[i] as f64 - reference.pts[0] as f64;
        let y = video.pts[j] as f64 - video.pts[0] as f64;
        ((y - x) * fps / 1e6).round() as i32
    };
    let mut unresolved = 0;
    let mut bad = vec![];
    let mut weak = vec![];
    for s in shots.iter_mut() {
        let mut offsets = vec![];
        let mut prior = None;
        let mut consecutive = 0usize;
        let mut edge = None;
        let mut transitions = Vec::new();
        for i in s.start_frame..s.end_frame {
            let Some(j) = map[i] else { continue };
            let direct = aligned[i];
            let neighbors = nearby(a.len(), i, 1).filter(|&k| k != i);
            let patch = FramePatch {
                start: j,
                end: j + 1,
                source_start: i,
                source_end: i + 1,
            };
            if direct > 0.10 && overwritten(a, b, &map, &aligned, i, j) {
                push_patch(
                    &mut scan,
                    patch,
                    "duplicate_frame",
                    fps,
                    &format!("成片第 {} 帧重复了邻帧，缺少对应的原画面。", j + 1),
                );
                continue;
            }
            if direct > 1.
                && neighbors.clone().any(|k| {
                    (i.max(k) == s.start_frame || i.max(k) == s.end_frame)
                        && difference(&a[i], &a[k]) > 6.
                        && mixed(&a[i], &a[k], &b[j])
                })
            {
                push_patch(
                    &mut scan,
                    patch,
                    "ghost_frame",
                    fps,
                    &format!("成片第 {} 帧混入了相邻镜头的画面。", j + 1),
                );
                continue;
            }
            if i > 0
                && j > 0
                && direct < 2.5
                && aligned[i - 1] < 2.5
                && map[i - 1] == Some(j - 1)
                && difference(&a[i], &a[i - 1]) > 3.
                && difference(&b[j], &b[j - 1]) > 3.
            {
                transitions.push(delay(i, j));
            }
            if direct < 4.
                && neighbors.clone().any(|k| {
                    (i.max(k) == s.start_frame || i.max(k) == s.end_frame)
                        && difference(&a[i], &a[k]) > 8.
                })
            {
                edge = Some(delay(i, j));
            }
            let mut best = (f64::INFINITY, j);
            let mut second = f64::INFINITY;
            for k in nearby(b.len(), j, 3) {
                let score = if k == j {
                    direct
                } else {
                    match_cost(&a[i], &b[k])
                };
                if score < best.0 {
                    second = best.0;
                    best = (score, k);
                } else {
                    second = second.min(score)
                }
            }
            if direct > 7.0 {
                if best.0 > 6.0 {
                    bad.push(i)
                } else {
                    unresolved += 1;
                }
            }
            let (cost, found) = best;
            if cost < 7.
                && second - cost > 0.18_f64.max(cost * 0.10)
                && nearby(a.len(), i, 2)
                    .filter(|&k| k != i)
                    .all(|k| match_cost(&a[k], &b[found]) > cost + 0.10)
            {
                // 独立双向核对不依赖全片对齐代价。相邻多个强锚点一致指向别帧，
                // 即使该镜的中位偏移为零，也不能通过或按静止画面补帧。
                if found != j {
                    consecutive = if prior
                        .is_some_and(|(u, v, w)| u + 1 == i && v + 1 == found && w + 1 == j)
                    {
                        consecutive + 1
                    } else {
                        1
                    };
                    prior = Some((i, found, j));
                    if consecutive >= 3 {
                        bad.extend([i - 2, i]);
                    }
                }
                offsets.push(delay(i, found));
            }
        }
        if offsets.is_empty() {
            offsets = transitions;
            if offsets.is_empty() {
                if let Some(d) = edge {
                    offsets.push(d)
                }
            }
        }
        s.video_matches = offsets.len();
        s.video_offset_frames = if offsets.is_empty() {
            weak.push((s.start_frame, s.end_frame));
            None
        } else {
            offsets.sort_unstable();
            Some(offsets[offsets.len() / 2])
        };
        scan.matched_frames += s.video_matches;
    }
    scan.patches.sort_by_key(|p| (p.start, p.source_start));
    let total: usize = scan
        .patches
        .iter()
        .map(|p| (p.source_end - p.source_start).max(p.end - p.start))
        .sum();
    if !regular && total > 0 {
        block(
            &mut scan,
            "video_mismatch",
            0,
            a.len(),
            fps,
            "变帧率参考片的时钟无法按固定帧格安全修补。",
        );
    } else if !bad.is_empty() {
        block(
            &mut scan,
            "video_mismatch",
            bad[0],
            bad[bad.len() - 1] + 1,
            fps,
            "部分画面与参考片无法对应，请核对剪辑版本及素材。",
        );
    } else if total > 16 || total * 8 > a.len().max(24) || unresolved > 4.max(a.len() / 100) {
        block(
            &mut scan,
            "video_mismatch",
            0,
            a.len(),
            fps,
            "不同镜头存在多处画面错位，无法作为少量局部坏帧修复。",
        );
    } else if (shots.len() == 1 && scan.matched_frames < 3.min(a.len())) || !weak.is_empty() {
        let range = weak.first().copied().unwrap_or((0, a.len()));
        block(
            &mut scan,
            "weak_video",
            range.0,
            range.1,
            fps,
            "静止、重复或过短的画面缺少可定位特征，请核对曲线和切点。",
        );
    }
    Ok(scan)
}

pub(super) fn decode_pair(
    tools: &FfmpegTools,
    reference: &Path,
    video: &Path,
) -> Result<PicturePair, EditorError> {
    let (a, b) = std::thread::scope(|scope| {
        let worker = scope.spawn(|| decode(tools, reference));
        let b = decode(tools, video);
        (worker.join(), b)
    });
    let reference = a.map_err(|_| invalid("参考画面解码中断"))??;
    Ok(PicturePair {
        reference,
        candidate: b?,
    })
}

pub(super) fn inspect(
    pictures: PicturePair,
    fps: f64,
    shots: &mut Vec<Shot>,
) -> Result<VideoScan, EditorError> {
    if !fps.is_finite() || fps <= 0. {
        return Err(invalid("无法核对参考帧率"));
    }
    inspect_decoded(&pictures.reference, &pictures.candidate, fps, shots)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn film(frames: Vec<Image>) -> Film {
        let pts = (0..frames.len()).map(|f| f as i64 * 40000).collect();
        Film {
            frames,
            pts,
            sync: Vec::new(),
        }
    }

    #[test]
    fn descriptor_stream_preserves_padding_vfr_and_half_open_windows() {
        let mut raw = Vec::new();
        for n in 1..=4 {
            raw.extend([n; SIZE]);
            for y in 0..SYNC_HEIGHT {
                raw.extend([n * 20 + y as u8; SYNC_WIDTH]);
                raw.extend([255; WIDTH - SYNC_WIDTH]);
            }
        }
        let (frames, sync) = fingerprints(&raw[..]).unwrap();
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[2], [3; SIZE]);
        let film = Film {
            frames,
            sync,
            pts: vec![850000, 889900, 965000, 1006100],
        };
        let (pts, pixels) = film.sync_window(889900, 1006100);
        assert_eq!(pts, [889900, 965000]);
        assert_eq!(pixels.len(), 2 * SYNC_PIXELS);
        assert_eq!(pixels[0], 40);
        assert_eq!(pixels[SYNC_PIXELS - 1], 57);
        assert_eq!(pixels[SYNC_PIXELS], 60);
        assert!(!pixels.contains(&255));
        assert!(fingerprints(&raw[..raw.len() - 1]).is_err());
    }

    fn movement(n: usize) -> Vec<Image> {
        (0..n)
            .map(|t| {
                std::array::from_fn(|i| {
                    // 包含细节和局部运动的同一构图，不用时间戳或文件名充当匹配依据。
                    let x = i % 56;
                    let y = i / 56;
                    if (x + t) % 28 < 9 && (5..20).contains(&y) {
                        222
                    } else {
                        (20 + (17 * i) % 89) as u8
                    }
                })
            })
            .collect()
    }

    fn scan(a: &[Image], b: &[Image]) -> VideoScan {
        inspect_decoded(&film(a.to_vec()), &film(b.to_vec()), 25., &mut vec![]).unwrap()
    }

    fn replay(a: &[Image], b: &[Image], result: &VideoScan) -> Vec<Image> {
        assert!(result.compatible, "{:?}", result.issues);
        let mut repaired = b.to_vec();
        for p in result.patches.iter().rev() {
            repaired.splice(
                p.start..p.end,
                a[p.source_start..p.source_end].iter().copied(),
            );
        }
        repaired
    }

    #[test]
    fn replacing_one_frame_is_not_a_count_change() {
        let a = movement(36);
        for (target, other) in [(0, 1), (17, 16), (21, 22), (35, 34)] {
            let mut b = a.clone();
            b[target] = b[other];
            let result = scan(&a, &b);
            assert_eq!(result.issues.len(), 1);
            assert_eq!(result.issues[0].kind, "duplicate_frame");
            assert_eq!(
                result.patches,
                [FramePatch {
                    start: target,
                    end: target + 1,
                    source_start: target,
                    source_end: target + 1
                }]
            );
            assert!(replay(&a, &b, &result) == a);
        }
    }

    #[test]
    fn inserted_and_missing_frames_shift_the_remaining_timeline() {
        let a = movement(44);
        for (cut, change) in [(0, -1), (21, -1), (43, -1), (7, 1), (36, 1)] {
            let mut b = a.clone();
            if change < 0 {
                b.remove(cut);
            } else {
                b.insert(cut, b[cut]);
            }
            let mut shots = vec![Shot::new(1, 0, 22, 25.), Shot::new(2, 22, 44, 25.)];
            let result =
                inspect_decoded(&film(a.clone()), &film(b.clone()), 25., &mut shots).unwrap();
            assert_eq!(result.issues.len(), 1);
            assert_eq!(
                result.issues[0].kind,
                if change < 0 {
                    "dropped_frame"
                } else {
                    "duplicate_frame"
                }
            );
            if cut < 22 {
                assert_eq!(shots[1].video_offset_frames, Some(change))
            }
            assert!(replay(&a, &b, &result) == a);
        }
        let mut b = a.clone();
        b.insert(6, b[6]);
        b.remove(31);
        let result = scan(&a, &b);
        assert_eq!(result.patches.len(), 2);
        assert!(replay(&a, &b, &result) == a);
    }

    #[test]
    fn cross_cut_ghost_is_repaired_without_altering_the_cut() {
        let mut a = movement(60);
        for image in &mut a[30..] {
            for p in image {
                *p = 255 - *p
            }
        }
        let mut b = a.clone();
        b[29] = std::array::from_fn(|k| ((a[29][k] as u16 * 3 + a[30][k] as u16) / 4) as u8);
        let mut shots = Vec::new();
        let result = inspect_decoded(&film(a.clone()), &film(b.clone()), 25., &mut shots).unwrap();
        assert!(shots.iter().any(|s| s.start_frame == 30));
        assert_eq!(result.issues.len(), 1);
        assert_eq!(result.issues[0].kind, "ghost_frame");
        assert!(replay(&a, &b, &result) == a);
    }

    #[test]
    fn shared_holds_and_slow_motion_are_not_damage() {
        let mut a = movement(30);
        a.splice(7..8, vec![a[7]; 12]);
        let slow: Vec<_> = a.into_iter().flat_map(|f| [f, f]).collect();
        let mut b = slow.clone();
        for image in &mut b {
            for p in image {
                *p = p.saturating_add(1)
            }
        }
        let result = scan(&slow, &b);
        assert!(result.patches.is_empty());
        assert!(result.issues.is_empty() && result.compatible);
    }

    #[test]
    fn consecutive_overwritten_frames_have_independent_source_positions() {
        let a = movement(80);
        let mut b = a.clone();
        b[22] = a[21];
        b[23] = a[21];
        let scan = scan(&a, &b);
        assert!(scan.issues.iter().all(|i| i.kind == "duplicate_frame"));
        assert!(replay(&a, &b, &scan) == a);
    }

    #[test]
    fn pts_holes_require_the_matching_visual_drop() {
        let a = film(movement(30));
        let mut b = film(a.frames.clone());
        b.pts.remove(8);
        b.frames.remove(8);
        let mut shots = vec![];
        let scan = inspect_decoded(&a, &b, 25., &mut shots).unwrap();
        assert!(scan.timed_gaps && scan.compatible);
        assert!(shots.iter().all(|s| s.video_offset_frames == Some(0)));
        b.pts[7] += 40000;
        let bad = inspect_decoded(&a, &b, 25., &mut vec![]).unwrap();
        assert!(!bad.compatible && bad.patches.is_empty());
    }

    #[test]
    fn mismatches_and_ambiguous_sources_are_never_patched() {
        let a = movement(45);
        let still = vec![[68; SIZE]; 45];
        let result = scan(&still, &still);
        assert!(!result.compatible && result.patches.is_empty());
        assert_eq!(result.issues[0].kind, "weak_video");
        for b in [&still[..], &a[..20]] {
            let result = scan(&a, b);
            assert!(!result.compatible && result.patches.is_empty());
            assert_eq!(result.issues.last().unwrap().kind, "video_mismatch");
        }
    }

    #[test]
    fn encoding_brightness_change_cannot_mask_a_duplicate_or_move_a_hold() {
        let mut a = movement(125);
        a[42] = a[41];
        a[58] = a[57];
        let mut b = a.clone();
        for f in &mut b {
            for x in f {
                *x = x.saturating_add(3);
            }
        }
        b[18] = b[17];
        b.remove(96);
        let checked = scan(&a, &b);
        assert!(checked.compatible);
        assert_eq!(checked.patches.len(), 2);
        assert_eq!(checked.patches[0].source_start, 18);
        assert_eq!(checked.patches[1].source_start, 96);
        assert!(scan(&a, &replay(&a, &b, &checked)).issues.is_empty());
    }
}
