//! 从 H.264 SPS NAL 读真实宽高：对标 Node 版 `11-media.js` 的
//! `parseHlsSpsResolution`（去仿真预防字节 + Exp-Golomb 解码）。
//!
//! 失败返回 `None`，不抛错。输入是 SPS NAL 的完整字节（含 1 字节 NAL 头）。

struct BitReader<'a> {
    b: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, bit: 0 }
    }

    fn u(&mut self, n: usize) -> Option<u32> {
        let mut v: u32 = 0;
        for _ in 0..n {
            if self.bit >= self.b.len() * 8 {
                return None;
            }
            v = (v << 1) | (((self.b[self.bit >> 3] >> (7 - (self.bit & 7))) & 1) as u32);
            self.bit += 1;
        }
        Some(v)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut z: u32 = 0;
        loop {
            if self.bit >= self.b.len() * 8 {
                return None;
            }
            if self.u(1)? == 1 {
                break;
            }
            z += 1;
            if z > 31 {
                return None;
            }
        }
        let v = ((1u64 << z) - 1 + self.u(z as usize)? as u64) as u32;
        Some(v)
    }

    fn se(&mut self) -> Option<i32> {
        let v = self.ue()? as i32;
        Some(if v % 2 == 0 { -(v / 2) } else { (v + 1) / 2 })
    }
}

const PROFILES: &[u32] = &[
    66, 77, 88, 100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135,
];
const CHROMA_PROFILES: &[u32] = &[
    100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135,
];

pub fn parse_sps_resolution(buf: &[u8]) -> Option<(u32, u32)> {
    // 去仿真预防字节：0x000003 → 0x0000
    let mut rbsp = Vec::with_capacity(buf.len());
    let mut i = 0;
    while i < buf.len() {
        if i + 2 < buf.len() && buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 3 {
            rbsp.push(0);
            rbsp.push(0);
            i += 3;
            continue;
        }
        rbsp.push(buf[i]);
        i += 1;
    }
    if rbsp.len() < 4 {
        return None;
    }
    let mut r = BitReader::new(&rbsp);
    let nal_header = r.u(8)?;
    if (nal_header & 0x80) != 0 || (nal_header & 0x1f) != 7 {
        return None;
    }
    let profile = r.u(8)?;
    r.u(8)?;
    r.u(8)?;
    r.ue()?;
    if !PROFILES.contains(&profile) {
        return None;
    }
    let mut chroma = 1u32;
    if CHROMA_PROFILES.contains(&profile) {
        chroma = r.ue()?;
        if chroma == 3 {
            r.u(1)?;
        }
        r.ue()?;
        r.ue()?;
        r.u(1)?;
        if r.u(1)? == 1 {
            let n = if chroma != 3 { 8 } else { 12 };
            for i in 0..n {
                if r.u(1)? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let mut last = 8i32;
                    let mut next = 8i32;
                    for _ in 0..size {
                        if next != 0 {
                            let d = r.se()?;
                            next = (last + d + 256) % 256;
                        }
                        last = if next != 0 { next } else { last };
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    let poc = r.ue()?;
    if poc == 0 {
        r.ue()?;
    } else if poc == 1 {
        r.u(1)?;
        r.se()?;
        r.se()?;
        let n = r.ue()?;
        for _ in 0..n {
            r.se()?;
        }
    }
    r.ue()?;
    r.u(1)?;
    let w_mbs = r.ue()? + 1;
    let h_map = r.ue()? + 1;
    let frame_only = r.u(1)?;
    if frame_only == 0 {
        r.u(1)?;
    }
    r.u(1)?; // direct_8x8_inference_flag
    let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0u32, 0u32, 0u32, 0u32);
    if r.u(1)? == 1 {
        crop_l = r.ue()?;
        crop_r = r.ue()?;
        crop_t = r.ue()?;
        crop_b = r.ue()?;
    }
    let (cu_x, cu_y): (u32, u32) = match chroma {
        1 => (2, 2 * (2 - frame_only)),
        2 => (2, 1),
        3 => (1, 1),
        _ => (1, 1),
    };
    let width = w_mbs * 16 - (crop_l + crop_r) * cu_x;
    let height = (2 - frame_only) * h_map * 16 - (crop_t + crop_b) * cu_y;
    if width == 0
        || height == 0
        || width < 176
        || height < 144
        || width > 8192
        || height > 8192
    {
        return None;
    }
    Some((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // 真实 SPS：黑煞女 1920x1080、大胸小姨子 1280x720（Node 版 quality-111.test.js 同款夹具）
    const SPS_1080P: &str = "67640028acd940780227e5c044000003000400000300c83c60c658";
    const SPS_720P: &str = "6764001facd9405005bb011000003e90000ea600f1831960";

    #[test]
    fn sps_real_nal() {
        assert_eq!(parse_sps_resolution(&hex(SPS_1080P)), Some((1920, 1080)));
        assert_eq!(parse_sps_resolution(&hex(SPS_720P)), Some((1280, 720)));
    }

    #[test]
    fn sps_garbage_truncated_empty_none() {
        assert_eq!(parse_sps_resolution(b"hello world"), None);
        let full = hex(SPS_1080P);
        assert_eq!(parse_sps_resolution(&full[..5]), None);
        assert_eq!(parse_sps_resolution(&[]), None);
    }
}
