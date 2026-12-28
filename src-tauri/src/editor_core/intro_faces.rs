//! Codex 提供镜头内的角色证据。macOS 用本机 Vision 复核真人面部与画内文字，
//! 不提取身份特征，也不上传额外帧。所有矩形均为左上原点的千分比边界。
use super::{
    ffmpeg::FfmpegTools,
    model::{ProjectFile, TrackClip},
};
use serde::{Deserialize, Serialize};

pub type Bounds = [u16; 4];

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Sighting {
    pub index: usize,
    pub name: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub face: Bounds,
    pub avoid: Vec<Bounds>,
    pub confidence: u8,
    pub evidence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_protagonist: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub face_angle: Option<String>,
}

pub fn valid(r: &Bounds) -> bool {
    r[0] < r[2] && r[1] < r[3] && r[2] <= 1000 && r[3] <= 1000
}

impl Sighting {
    pub fn usable_for(&self, width: u32, height: u32) -> bool {
        let f = self.face;
        let landscape = super::speed_policy::is_landscape_16_9(width, height);
        let (min_w, min_h) = if landscape { (28, 65) } else { (40, 90) };
        valid(&f)
            && f[3] - f[1] >= min_h
            && f[2] - f[0] >= min_w
            && (70..=100).contains(&self.confidence)
            && self.end_ms > self.start_ms
            && self.avoid.len() <= 24
            && self.avoid.iter().all(valid)
            && !self.evidence.trim().is_empty()
            && self.evidence.chars().count() <= 160
            && !self.evidence.contains("://")
            && !self.evidence.contains('\n')
            && self.is_protagonist != Some(false)
            && !matches!(
                self.face_angle.as_deref().map(str::trim),
                Some("back" | "occluded" | "distant")
            )
    }

    pub fn usable(&self) -> bool {
        self.usable_for(540, 960)
    }
}

pub fn overlaps(a: Bounds, b: Bounds) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

fn head([l, t, r, b]: Bounds) -> Bounds {
    let (x, y) = ((r - l) / 7, (b - t) / 4);
    [
        l.saturating_sub(x),
        t.saturating_sub(y),
        (r + x).min(1000),
        (b + y / 2).min(1000),
    ]
}

#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default, Copy, Clone)]
struct Observation {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    confidence: f32,
    text: i32,
}

#[cfg(target_os = "macos")]
extern "C" {
    fn hm_intro_observations(
        data: *const u8,
        width: i32,
        height: i32,
        out: *mut Observation,
        cap: i32,
        detect_text: i32,
    ) -> i32;
}

/// 待显示区间使用精剪后的主轨（含真实变速缓存），不是随意截取的原文件起点。
/// `grounded` 为 true 时表示分镜人物表或对白说话人已佐证该角色在场：仍执行全量人脸/文字避让采集，
/// 但不因跪姿/侧脸/低光照导致的局部人脸检测漏检而拒挂登场卡。
pub fn inspect(
    tools: &FfmpegTools,
    p: &ProjectFile,
    clip: &TrackClip,
    start: u64,
    end: u64,
    sight: &Sighting,
    grounded: bool,
) -> Result<Vec<Bounds>, &'static str> {
    let mut blocked = vec![head(sight.face)];
    blocked.extend_from_slice(&sight.avoid);
    #[cfg(target_os = "macos")]
    {
        let file = p.find_media(&clip.media_id).ok_or("素材不可用")?;
        let ratio = p.width as f64 / p.height.max(1) as f64;
        let landscape = super::speed_policy::is_landscape_16_9(p.width, p.height);
        let (min_obs_w, min_obs_h, min_obs_conf) = if landscape {
            (0.025_f32, 0.060_f32, 0.35_f32)
        } else {
            (0.035_f32, 0.085_f32, 0.40_f32)
        };
        let (w, h) = if ratio >= 1. {
            (640, (320. / ratio).round() as i32 * 2)
        } else {
            ((320. * ratio).round() as i32 * 2, 640)
        };
        if w < 80
            || h < 80
            || start < clip.start_ms
            || end > clip.end_ms()
            || end <= start
            || end - start > 3600
        {
            return Err("复核区间无效");
        }
        let offset =
            (clip.source_in_ms as f64 + (start - clip.start_ms) as f64 * clip.speed) / 1000.;
        let duration = (end - start) as f64 * clip.speed / 1000.;
        let vf = format!("setpts=(PTS-STARTPTS)/{:.8},fps=8,scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1",clip.speed);
        let out = super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-ss",
                &format!("{offset:.6}"),
                "-t",
                &format!("{duration:.6}"),
                "-i",
            ])
            .arg(&file.path)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-sn",
                "-dn",
                "-vf",
                &vf,
                "-frames:v",
                "30",
                "-pix_fmt",
                "bgra",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
            .map_err(|_| "无法提取复核帧")?;
        let size = (w * h * 4) as usize;
        let frames = out.stdout.len() / size;
        let min_frames = ((end - start) * 8 / 1000).saturating_sub(2).clamp(3, 10) as usize;
        if !out.status.success()
            || out.stdout.len() % size != 0
            || frames < min_frames
            || frames as u64 + 2 < (end - start) * 8 / 1000
        {
            return Err("没有足够的复核帧");
        }
        let mut regions = [Observation::default(); 64];
        let mut visible = 0usize;
        let target_head = head(sight.face);
        for (i, frame) in out.stdout.chunks_exact(size).enumerate() {
            // SAFETY: frame 恰为 w*h*4 字节，数组容量按元素传递；函数同步返回且不留存指针。
            let n = unsafe {
                hm_intro_observations(
                    frame.as_ptr(),
                    w,
                    h,
                    regions.as_mut_ptr(),
                    regions.len() as i32,
                    i32::from(i % 2 == 0),
                )
            };
            if !(0..=regions.len() as i32).contains(&n) {
                return Err("本机人脸复核未完成");
            }
            let mut found = false;
            for obs in &regions[..n as usize] {
                let unit = |v: f32| (v * 1000.).round().clamp(0., 1000.) as u16;
                let r = [
                    unit(obs.x),
                    unit(obs.y),
                    unit(obs.x + obs.w),
                    unit(obs.y + obs.h),
                ];
                if !valid(&r) {
                    continue;
                }
                if obs.text != 0 {
                    if obs.w >= 0.035 && obs.h >= 0.012 {
                        blocked.push(r);
                    }
                    continue;
                }
                blocked.push(head(r));
                // 用目标所占区域与实测框的重叠或中心落入头廓来核对人脸，兼容中景/微侧脸。
                let f = sight.face;
                let area = |r: Bounds| (r[2] - r[0]) as u32 * (r[3] - r[1]) as u32;
                let intersection = [
                    r[0].max(f[0]),
                    r[1].max(f[1]),
                    r[2].min(f[2]),
                    r[3].min(f[3]),
                ];
                let cx = (r[0] as u32 + r[2] as u32) / 2;
                let cy = (r[1] as u32 + r[3] as u32) / 2;
                let center_in_head = cx >= target_head[0] as u32
                    && cx <= target_head[2] as u32
                    && cy >= target_head[1] as u32
                    && cy <= target_head[3] as u32;
                if obs.confidence >= min_obs_conf
                    && obs.h >= min_obs_h
                    && obs.w >= min_obs_w
                    && (center_in_head
                        || (valid(&intersection)
                            && area(intersection) * 8 >= area(r) + area(f)))
                {
                    found = true;
                }
            }
            if found {
                visible += 1;
            }
        }
        if !grounded && (visible == 0 || visible * 5 < frames * 2) {
            return Err("清晰露脸时间不足");
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (tools, p, clip, start, end, grounded);
    Ok(blocked)
}

/// 轻量采集区间内所有人脸与画内文字避让框（不阻断落位），供分镜/对白兜底人物卡与场景介绍卡避让使用。
pub fn collect_obstacles(
    tools: &FfmpegTools,
    p: &ProjectFile,
    clip: &TrackClip,
    start: u64,
    end: u64,
) -> (Vec<Bounds>, Option<Bounds>) {
    let mut blocked = Vec::new();
    let mut largest_face: Option<(u32, Bounds)> = None;
    #[cfg(target_os = "macos")]
    {
        let Some(file) = p.find_media(&clip.media_id) else {
            return (blocked, None);
        };
        if !std::path::Path::new(&file.path).is_file()
            || start < clip.start_ms
            || end > clip.end_ms()
            || end <= start
            || end - start > 6000
        {
            return (blocked, None);
        }
        let ratio = p.width as f64 / p.height.max(1) as f64;
        let (w, h) = if ratio >= 1. {
            (640, (320. / ratio).round() as i32 * 2)
        } else {
            ((320. * ratio).round() as i32 * 2, 640)
        };
        if w < 80 || h < 80 {
            return (blocked, None);
        }
        let offset =
            (clip.source_in_ms as f64 + (start - clip.start_ms) as f64 * clip.speed) / 1000.;
        let duration = (end - start) as f64 * clip.speed / 1000.;
        let vf = format!(
            "setpts=(PTS-STARTPTS)/{:.8},fps=2,scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1",
            clip.speed
        );
        let Ok(out) = super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-ss",
                &format!("{offset:.6}"),
                "-t",
                &format!("{duration:.6}"),
                "-i",
            ])
            .arg(&file.path)
            .args([
                "-map",
                "0:v:0",
                "-an",
                "-sn",
                "-dn",
                "-vf",
                &vf,
                "-frames:v",
                "6",
                "-pix_fmt",
                "bgra",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
        else {
            return (blocked, None);
        };
        let size = (w * h * 4) as usize;
        if !out.status.success() || size == 0 || out.stdout.len() % size != 0 {
            return (blocked, None);
        }
        let mut regions = [Observation::default(); 64];
        for frame in out.stdout.chunks_exact(size) {
            let n = unsafe {
                hm_intro_observations(
                    frame.as_ptr(),
                    w,
                    h,
                    regions.as_mut_ptr(),
                    regions.len() as i32,
                    1,
                )
            };
            if !(0..=regions.len() as i32).contains(&n) {
                continue;
            }
            for obs in &regions[..n as usize] {
                let unit = |v: f32| (v * 1000.).round().clamp(0., 1000.) as u16;
                let r = [
                    unit(obs.x),
                    unit(obs.y),
                    unit(obs.x + obs.w),
                    unit(obs.y + obs.h),
                ];
                if !valid(&r) {
                    continue;
                }
                if obs.text != 0 {
                    if obs.w >= 0.035 && obs.h >= 0.012 {
                        blocked.push(r);
                    }
                    continue;
                }
                blocked.push(head(r));
                let a = (r[2] - r[0]) as u32 * (r[3] - r[1]) as u32;
                if largest_face.is_none_or(|(best, _)| a > best) {
                    largest_face = Some((a, r));
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (tools, p, clip, start, end);
    (blocked, largest_face.map(|(_, b)| b))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn must_have_credible_face_with_valid_obstacles() {
        let mut v = Sighting {
            index: 1,
            name: "阿林".into(),
            start_ms: 200,
            end_ms: 3200,
            face: [250, 200, 600, 620],
            avoid: vec![],
            confidence: 95,
            evidence: "接过钥匙，转头望向车手".into(),
            is_protagonist: None,
            face_angle: None,
        };
        assert!(v.usable());
        v.confidence = 67;
        assert!(!v.usable());
        v.confidence = 98;
        v.avoid.push([300, 200, 2100, 600]);
        assert!(!v.usable());
        v.avoid.clear();
        v.face = [300, 300, 317, 338];
        assert!(!v.usable());
        v.face = [900, 400, 350, 580];
        assert!(!v.usable());
        assert!(overlaps(head([200, 300, 500, 750]), [256, 230, 370, 305]));
    }

    #[test]
    fn rejects_non_protagonist_and_back_angle_sightings() {
        let mut s = Sighting {
            index: 0,
            name: "阿林".into(),
            start_ms: 0,
            end_ms: 1200,
            face: [250, 200, 600, 620],
            avoid: vec![],
            confidence: 95,
            evidence: "主角正脸清晰".into(),
            is_protagonist: Some(true),
            face_angle: Some("front".into()),
        };
        assert!(s.usable());
        s.is_protagonist = Some(false);
        assert!(!s.usable());
        s.is_protagonist = Some(true);
        s.face_angle = Some("back".into());
        assert!(!s.usable());
        s.face_angle = Some("side".into());
        assert!(s.usable());
    }

    #[test]
    fn landscape_16_9_accepts_medium_shot_faces_and_confidence_70_plus() {
        let mut s = Sighting {
            index: 0,
            name: "高照".into(),
            start_ms: 100,
            end_ms: 2600,
            face: [300, 200, 340, 275], // w=40, h=75 (medium shot in 16:9)
            avoid: vec![],
            confidence: 75,
            evidence: "多人同框跪姿正侧脸".into(),
            is_protagonist: Some(true),
            face_angle: Some("three_quarter".into()),
        };
        assert!(s.usable_for(1920, 1080));
        assert!(!s.usable_for(540, 960));
        s.confidence = 67;
        assert!(!s.usable_for(1920, 1080));
    }

    #[test]
    fn sighting_ignores_future_unknown_fields() {
        let raw = serde_json::json!({
            "index": 1,
            "name": "阿林",
            "start_ms": 200,
            "end_ms": 3200,
            "face": [250, 200, 600, 620],
            "avoid": [],
            "confidence": 95,
            "evidence": "接过钥匙，转头望向车手",
            "future_pose_hint": "relaxed"
        });
        let sight: Sighting = serde_json::from_value(raw).expect("should ignore unknown fields");
        assert!(sight.usable());
    }
}
