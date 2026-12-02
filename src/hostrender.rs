//! The glasses' host render ("late warp", LSR), ported from xreal-spaces (`HostRender.swift`).
//!
//! We draw every screen from our head pose, stamp each frame with the pose it was drawn for (the
//! frame's top two rows), and stream our head poses to the glasses' remote tracker. Just before each
//! 32-line strip lights up, the X1 turns it from the frame's pose to the newest head pose, and it also
//! does the lens correction: we draw a plain perspective picture spanning the displays' real angle.
//!
//! Formats from pablo-collantes/xreal-spatial-desk (firmware 2.1.0, proven on an XREAL 1S); checked byte
//! for byte against the same golden data as the Mac app (`tests/hostrender-golden.txt`).
//!
//! Axes: OpenGL camera (x right, y up, looking down -z), head -> world, quaternions as x y z w.

pub const HEARTBEAT: u16 = 0x2710;
pub const SCENE_MODE: u16 = 0x2829; // {1: 1} host render on; empty set = off
pub const DEVICE_MESSAGE: u16 = 0x2AF8;

const PERCEPTION_CATEGORY: u64 = 0x10;
const RENDERING_CATEGORY: u64 = 32;
const REMOTE_TRACKER: &str = "nr_perception_head_tracking_remote";
/// The remote tracker's 3DoF consumer: poses in ns on the glasses' IMU clock.
const DEFINITION_3DOF: u64 = 1;
/// Any value; the record's and the poses' GUIDs must match (same as the reference, for byte checks).
const GUID_HIGH: u64 = 0x5844_4553_0000_0001;
const MAGIC: u32 = 0x5AF4_8B7B;
const MAGIC_LOW: u32 = 0xB2DC_F8E6;
const WARP_FULL: u64 = 2;
pub const RECORD_ROWS: usize = 2;
const PIXELS_PER_BYTE: usize = 9;
const FRAMING: usize = 4;

/// Half-angle tangent of a 1S's displays (960 / fx of its factory calibration, 42.2° wide), used
/// until the glasses' own calibration is read.
pub const DEFAULT_TAN_X: f64 = 0.3855;
/// The warp's stable plane, metres ahead. XREAL's SDK sends 100 km: rotation only (the Mac default).
pub const PLANE_DISTANCE: f32 = 100_000.0;

/// x y z w
pub type Quat4 = [f32; 4];

// ---- Protobuf (proto3: zero values left out, as the glasses' parser expects) ----

#[derive(Default, Clone)]
struct Proto(Vec<u8>);

impl Proto {
    fn raw(&mut self, mut v: u64) {
        while v & !0x7F != 0 {
            self.0.push((v & 0x7F) as u8 | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    fn varint(&mut self, field: u64, v: u64) {
        if v == 0 {
            return;
        }
        self.raw(field << 3);
        self.raw(v);
    }
    fn float(&mut self, field: u64, v: f32) {
        if v.to_bits() == 0 {
            return;
        }
        self.raw(field << 3 | 5);
        self.0.extend_from_slice(&v.to_bits().to_le_bytes());
    }
    fn message(&mut self, field: u64, m: &Proto) {
        self.raw(field << 3 | 2);
        self.raw(m.0.len() as u64);
        self.0.extend_from_slice(&m.0);
    }
    fn rotation(q: Quat4) -> Proto {
        let mut p = Proto::default();
        p.float(1, q[0]);
        p.float(2, q[1]);
        p.float(3, q[2]);
        p.float(4, q[3]);
        p
    }
}

fn be32(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

fn device_frame(payload: &[u8]) -> Vec<u8> {
    let mut out = DEVICE_MESSAGE.to_be_bytes().to_vec();
    out.extend_from_slice(&be32(payload.len() as u32));
    out.extend_from_slice(payload);
    out
}

/// Device message 0x2AF8 carrying one head pose (head -> world, x y z w) at `timestamp_ns` on the
/// glasses' IMU clock: `u16 BE command | u32 BE length | body` (no transaction id), a 32-byte LE header
/// (category, description length at 16, message length at 28), the description, then
/// `PerceptionMsg {1: GUID, 3: definition, 4: DevicePose {1: {1: position, 2: rotation}, 2: time}}`.
pub fn pose_message(q: Quat4, timestamp_ns: u64) -> Vec<u8> {
    let (mut transform, mut pose, mut guid, mut msg) = (Proto::default(), Proto::default(), Proto::default(), Proto::default());
    transform.message(1, &Proto::default());
    transform.message(2, &Proto::rotation(q));
    pose.message(1, &transform);
    pose.varint(2, timestamp_ns);
    guid.varint(1, GUID_HIGH);
    guid.varint(2, DEFINITION_3DOF);
    msg.message(1, &guid);
    msg.varint(3, DEFINITION_3DOF);
    msg.message(4, &pose);
    let desc = REMOTE_TRACKER.as_bytes();
    let mut body = vec![0u8; 32];
    body[0..8].copy_from_slice(&PERCEPTION_CATEGORY.to_le_bytes());
    body[16..20].copy_from_slice(&(desc.len() as u32).to_le_bytes());
    body[28..32].copy_from_slice(&(msg.0.len() as u32).to_le_bytes());
    body.extend_from_slice(desc);
    body.extend_from_slice(&msg.0);
    device_frame(&body)
}

/// Glasses mode LSR: render message 205 `{3: 2}` inside a device message of category 32. No reply.
pub fn late_warp_message() -> Vec<u8> {
    let inner = [0x00u8, 205, 0, 0, 0, 2, 0x18, 2];
    let mut body = vec![0u8; 32];
    body[0..8].copy_from_slice(&RENDERING_CATEGORY.to_le_bytes());
    body[28..32].copy_from_slice(&(inner.len() as u32).to_le_bytes());
    body.extend_from_slice(&inner);
    device_frame(&body)
}

/// Heartbeat 0x2710 (every 50 ms on the connection that holds host render): 33 bytes, 1 then our clock.
pub fn heartbeat(host_ns: u64) -> Vec<u8> {
    let mut body = [0u8; 33];
    body[0] = 1;
    body[1..9].copy_from_slice(&host_ns.to_le_bytes());
    let mut out = HEARTBEAT.to_be_bytes().to_vec();
    out.extend_from_slice(&be32(33));
    out.extend_from_slice(&body);
    out
}

/// `FrameEmbeddedInfo` for one picture for both eyes: the pose it was drawn from, signed half-angle
/// tangents for the whole picture, the stable plane, full late warp. `named`: the GUID that points the
/// glasses at our pose stream; without it the record says "no turn" and `q` must be identity.
pub fn payload(q: Quat4, tan_x: f32, tan_y: f32, pose_ns: u64, frame: u64, named: bool, plane_distance: f32) -> Vec<u8> {
    let (mut pose, mut fov, mut point, mut normal, mut eye, mut body) =
        (Proto::default(), Proto::default(), Proto::default(), Proto::default(), Proto::default(), Proto::default());
    pose.message(1, &Proto::default());
    pose.message(2, &Proto::rotation(q));
    fov.float(1, -tan_x);
    fov.float(2, tan_x);
    fov.float(3, tan_y);
    fov.float(4, -tan_y);
    point.float(3, -plane_distance);
    normal.float(3, 1.0);
    body.varint(3, WARP_FULL);
    body.varint(7, pose_ns);
    if named {
        body.varint(4, GUID_HIGH);
        body.varint(5, DEFINITION_3DOF);
    }
    eye.message(2, &pose);
    eye.message(3, &fov);
    eye.message(4, &point);
    eye.message(5, &normal);
    body.message(8, &eye);
    body.varint(9, frame);
    let mut out = MAGIC.to_le_bytes().to_vec();
    out.extend_from_slice(&be32(body.0.len() as u32));
    out.extend_from_slice(&MAGIC_LOW.to_le_bytes());
    out.extend_from_slice(&body.0);
    out
}

/// The pixel code: each byte as 9 pixels (8 data pixels, bit 0 leftmost, white = 1; then a parity
/// pixel, white when the byte has an even number of ones), framed `[len lo][len hi][lo + hi + 0x3F]
/// payload [sum]`, black after it. One row of `width` 0/1 values, or None if it doesn't fit.
pub fn bits(payload: &[u8], width: usize) -> Option<Vec<u8>> {
    let n = payload.len();
    if n > width / PIXELS_PER_BYTE - FRAMING {
        return None;
    }
    let mut framed = vec![(n & 0xFF) as u8, ((n >> 8) & 0xFF) as u8, ((n + (n >> 8) + 0x3F) & 0xFF) as u8];
    let mut sum = 0usize;
    for &p in payload {
        framed.push(p);
        sum += p as usize;
    }
    framed.push((sum & 0xFF) as u8);
    let mut row = vec![0u8; width];
    for (i, byte) in framed.iter().enumerate() {
        let mut ones = 0;
        for bit in 0..8 {
            if byte >> bit & 1 == 1 {
                row[i * PIXELS_PER_BYTE + bit] = 1;
                ones += 1;
            }
        }
        if ones % 2 == 0 {
            row[i * PIXELS_PER_BYTE + 8] = 1;
        }
    }
    Some(row)
}

/// The record as one RGBA8 row `width` pixels wide (white / black, opaque). None if it doesn't fit.
pub fn record_row(q: Quat4, tan_x: f32, tan_y: f32, frame: u64, named: bool, width: usize) -> Option<Vec<u8>> {
    let row = bits(&payload(q, tan_x, tan_y, 0, frame, named, PLANE_DISTANCE), width)?;
    let mut out = vec![0u8; width * 4];
    for (i, &b) in row.iter().enumerate() {
        let v = if b == 1 { 255 } else { 0 };
        out[i * 4..i * 4 + 4].copy_from_slice(&[v, v, v, 255]);
    }
    Some(out)
}

/// Reads a row of 0/1 pixels back into the payload; None if framing, parity or checksum is wrong.
pub fn decode(row: &[u8]) -> Option<Vec<u8>> {
    let byte = |i: usize| -> Option<u8> {
        if (i + 1) * PIXELS_PER_BYTE > row.len() {
            return None;
        }
        let (mut v, mut ones) = (0u8, 0);
        for bit in 0..8 {
            if row[i * PIXELS_PER_BYTE + bit] == 1 {
                v |= 1 << bit;
                ones += 1;
            }
        }
        let parity = row[i * PIXELS_PER_BYTE + 8] == 1;
        (parity == (ones % 2 == 0)).then_some(v)
    };
    let (lo, hi, check) = (byte(0)?, byte(1)?, byte(2)?);
    if check != ((lo as usize + hi as usize + 0x3F) & 0xFF) as u8 {
        return None;
    }
    let n = lo as usize | (hi as usize) << 8;
    let mut out = Vec::with_capacity(n);
    let mut sum = 0usize;
    for i in 0..n {
        let b = byte(3 + i)?;
        out.push(b);
        sum += b as usize;
    }
    (byte(3 + n)? == (sum & 0xFF) as u8).then_some(out)
}

// ---- Factory calibration (control 0x271F, a JSON string) ----

/// Half-angle tangent: `resolution[0] / 2 / fx`, fx the mean of both displays' `k_*_display[0]`.
pub fn tan_x_from_calibration(json: &serde_json::Value) -> Option<f64> {
    let d = json.get("display")?;
    let w = d.get("resolution")?.get(0)?.as_f64()?;
    let fl = d.get("k_left_display")?.get(0)?.as_f64()?;
    let fr = d.get("k_right_display")?.get(0)?.as_f64()?;
    if fl <= 0.0 || fr <= 0.0 {
        return None;
    }
    let t = w / 2.0 / ((fl + fr) / 2.0);
    (t > 0.2 && t < 0.7).then_some(t)
}

/// The displays' rotation in the IMU's frame (x y z w, display -> IMU, camera axes; both eyes averaged).
pub fn display_rotation_from_calibration(json: &serde_json::Value) -> Option<[f64; 4]> {
    let d = json.get("display")?;
    if d.get("target_type")?.as_str()? != "IMU" {
        return None;
    }
    let get4 = |k: &str| -> Option<[f64; 4]> {
        let a = d.get(k)?.as_array()?;
        if a.len() != 4 {
            return None;
        }
        Some([a[0].as_f64()?, a[1].as_f64()?, a[2].as_f64()?, a[3].as_f64()?])
    };
    let a = get4("target_q_left_display")?;
    let mut b = get4("target_q_right_display")?;
    if a.iter().zip(&b).map(|(x, y)| x * y).sum::<f64>() < 0.0 {
        b = b.map(|v| -v);
    }
    let q: Vec<f64> = a.iter().zip(&b).map(|(x, y)| x + y).collect();
    let n = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    (n > 0.5).then(|| [q[0] / n, q[1] / n, q[2] / n, q[3] / n])
}

/// The gyro's offset per temperature (`IMU.device_1.gyro_bias_temp_data`: °C, rad/s in sensor axes).
pub fn gyro_temperature_table(json: &serde_json::Value) -> Option<Vec<(f64, [f64; 3])>> {
    let rows = json.get("IMU")?.get("device_1")?.get("gyro_bias_temp_data")?.as_array()?;
    let mut out: Vec<(f64, [f64; 3])> = rows
        .iter()
        .filter_map(|r| {
            let t = r.get("temp")?.as_f64()?;
            let b = r.get("bias")?.as_array()?;
            if b.len() != 3 {
                return None;
            }
            Some((t, [b[0].as_f64()?, b[1].as_f64()?, b[2].as_f64()?]))
        })
        .collect();
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    (out.len() >= 2).then_some(out)
}

/// Whether host render is known on this firmware (2.1.0 or later).
pub fn firmware_supports_host_render(version: &str) -> bool {
    let parts: Vec<u32> = version.split('.').take(2).filter_map(|p| p.trim().parse().ok()).collect();
    parts.len() == 2 && (parts[0] > 2 || (parts[0] == 2 && parts[1] >= 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn golden(key: &str) -> String {
        let text = include_str!("../tests/hostrender-golden.txt");
        text.lines().find_map(|l| l.strip_prefix(&format!("{key} "))).unwrap().to_string()
    }
    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }
    const Q: Quat4 = [0.0123, -0.4567, 0.0089, 0.8895];

    #[test]
    fn pose_message_matches_reference() {
        assert_eq!(hex(&pose_message(Q, 123_456_789_012_345)), golden("pose"));
    }

    #[test]
    fn record_payload_matches_reference() {
        // The golden data was made with the stable plane at 1.6 m (the reference's).
        assert_eq!(hex(&payload(Q, 0.3855, 0.2409375, 987_654_321, 42, true, 1.6)), golden("payload_named"));
        assert_eq!(hex(&payload([0., 0., 0., 1.], 0.3855, 0.2409375, 0, 7, false, 1.6)), golden("payload_unnamed"));
    }

    #[test]
    fn pixel_code_matches_reference_and_decodes() {
        let p = payload(Q, 0.3855, 0.2409375, 987_654_321, 42, true, 1.6);
        let row = bits(&p, 1920).unwrap();
        let s: String = row.iter().map(|b| b.to_string()).collect();
        assert_eq!(s, golden("row"));
        assert_eq!(decode(&row), Some(p));
        let mut broken = row.clone();
        broken[40] ^= 1;
        assert_eq!(decode(&broken), None);
        let rgba = record_row(Q, 0.3855, 0.2409375, 1, true, 1920).unwrap();
        assert!(rgba.len() == 1920 * 4 && rgba.iter().all(|&v| v == 0 || v == 255));
    }

    #[test]
    fn control_messages() {
        let lsr = late_warp_message();
        let want = format!("2af800000028{}{}{}{}", "2000000000000000", "00".repeat(20), "08000000", "00cd000000021802");
        assert_eq!(hex(&lsr), want);
        let hb = heartbeat(0x0102030405060708);
        assert!(hb.len() == 39 && hb[0] == 0x27 && hb[1] == 0x10 && hb[5] == 33 && hb[6] == 1 && hb[7] == 0x08 && hb[14] == 0x01);
    }

    #[test]
    fn firmware_gate() {
        assert!(firmware_supports_host_render("2.1.0"));
        assert!(firmware_supports_host_render("3.0"));
        assert!(!firmware_supports_host_render("2.0.9"));
        assert!(!firmware_supports_host_render("garbage"));
    }
}

#[cfg(test)]
mod captured {
    /// XR_WARP_ROWS=<raw rgb, 1920 wide> cargo test captured -- --ignored --nocapture
    #[test]
    #[ignore]
    fn decode_captured_rows() {
        let path = std::env::var("XR_WARP_ROWS").unwrap();
        let d = std::fs::read(path).unwrap();
        for r in 0..2 {
            let row: Vec<u8> = d[r * 1920 * 3..(r + 1) * 1920 * 3].chunks(3).map(|p| (p[0] > 127) as u8).collect();
            let got = super::decode(&row);
            println!("row {r}: {:?}", got.as_ref().map(|p| (p.len(), p.iter().take(24).map(|b| format!("{b:02x}")).collect::<String>())));
        }
    }
}
