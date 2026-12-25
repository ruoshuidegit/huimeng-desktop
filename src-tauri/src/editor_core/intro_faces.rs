//! Codex 提供镜头内的角色证据。macOS 用本机 Vision 复核真人面部与画内文字，
//! 不提取身份特征，也不上传额外帧。所有矩形均为左上原点的千分比边界。
use super::{
    ffmpeg::FfmpegTools,
    model::{ProjectFile, TrackClip},
};
use serde::{Deserialize, Serialize};

pub type Bounds = [u16; 4];

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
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
    pub fn usable(&self) -> bool {
        let f = self.face;
        valid(&f)
            && f[3] - f[1] >= 130
            && f[2] - f[0] >= 48
            && (85..=100).contains(&self.confidence)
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
pub fn inspect(
    tools: &FfmpegTools,
    p: &ProjectFile,
    clip: &TrackClip,
    start: u64,
    end: u64,
    sight: &Sighting,
) -> Result<Vec<Bounds>, &'static str> {
    let mut blocked = vec![head(sight.face)];
    blocked.extend_from_slice(&sight.avoid);
    #[cfg(target_os = "macos")]
    {
        let file = p.find_media(&clip.media_id).ok_or("素材不可用")?;
        let ratio = p.width as f64 / p.height.max(1) as f64;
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
        let (mut visible, mut missed) = (0, 0);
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
                // 用目标所占区域与实测框的重叠来核对确有正脸，不用另一侧路人的脸作证。
                let f = sight.face;
                let area = |r: Bounds| (r[2] - r[0]) as u32 * (r[3] - r[1]) as u32;
                let intersection = [
                    r[0].max(f[0]),
                    r[1].max(f[1]),
                    r[2].min(f[2]),
                    r[3].min(f[3]),
                ];
                if obs.confidence >= 0.53
                    && obs.h >= 0.125
                    && obs.w >= 0.046
                    && valid(&intersection)
                    && area(intersection) * 5 >= area(r) + area(f)
                {
                    found = true;
                }
            }
            if found {
                visible += 1;
                missed = 0;
            } else {
                missed += 1;
            }
            if missed >= 4 || (i == 1 && visible == 0) {
                return Err("主角脸部不够连续清晰");
            }
        }
        if visible * 3 < frames * 2 || missed >= 2 {
            return Err("清晰露脸时间不足");
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (tools, p, clip, start, end);
    Ok(blocked)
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
}
