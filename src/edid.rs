//! EDID patching: mark a display as a head-mounted (non-desktop) device.
//!
//! The XREAL 1S EDID doesn't flag itself as an HMD, so the kernel reports the DRM
//! connector property `non-desktop = 0` and Hyprland drives it as a normal monitor and
//! refuses to offer it over `wp_drm_lease_v1`. The kernel sets `non-desktop` when the
//! EDID carries a DisplayID 2.0 extension whose "product primary use case" is
//! head-mounted VR (7) or AR (8) (drm_edid.c `update_displayid_info`). We append such
//! a block; all timings are left untouched.
//!
//! The patched EDID is loaded at runtime via debugfs `edid_override`
//! (scripts/edid-override.sh), or persistently via `drm.edid_firmware=`. `xr-warp edid-patch`
//! writes it (from the glasses' connector in sysfs by default).

pub const EDID_BLOCK: usize = 128;
pub const DISPLAYID_EXT_TAG: u8 = 0x70;
pub const DISPLAYID_VER_20: u8 = 0x20;
pub const PRIMARY_USE_HMD_VR: u8 = 0x07;
pub const PRIMARY_USE_HMD_AR: u8 = 0x08;

#[derive(Debug, PartialEq, Eq)]
pub enum EdidError {
    BadLength(usize),
    BadHeader,
    BadChecksum(usize),
    TooManyExtensions,
}

impl std::fmt::Display for EdidError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "edid: {self:?}")
    }
}
impl std::error::Error for EdidError {}

fn checksum_byte(block: &[u8]) -> u8 {
    let s = block[..EDID_BLOCK - 1].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    0u8.wrapping_sub(s)
}

pub fn validate(edid: &[u8]) -> Result<(), EdidError> {
    if edid.len() < EDID_BLOCK || !edid.len().is_multiple_of(EDID_BLOCK) {
        return Err(EdidError::BadLength(edid.len()));
    }
    if edid[..8] != [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00] {
        return Err(EdidError::BadHeader);
    }
    if edid[126] as usize + 1 != edid.len() / EDID_BLOCK {
        return Err(EdidError::BadLength(edid.len()));
    }
    for (i, b) in edid.chunks(EDID_BLOCK).enumerate() {
        if b.iter().fold(0u8, |a, &x| a.wrapping_add(x)) != 0 {
            return Err(EdidError::BadChecksum(i));
        }
    }
    Ok(())
}

/// Does this EDID already carry a DisplayID 2.x HMD primary-use-case block?
pub fn is_hmd(edid: &[u8]) -> bool {
    edid.as_chunks::<EDID_BLOCK>().0.iter().skip(1).any(|b| {
        b[0] == DISPLAYID_EXT_TAG
            && (b[1] & 0xf0) == DISPLAYID_VER_20
            && (b[3] == PRIMARY_USE_HMD_VR || b[3] == PRIMARY_USE_HMD_AR)
    })
}

/// One 128-byte DisplayID 2.0 extension block declaring `primary_use`.
///
/// Layout: [0]=0x70 | section: rev, bytes, primary_use, ext_count, data blocks...,
/// section checksum | zero padding | [127] EDID block checksum.
/// The kernel only evaluates the primary use case while iterating data blocks, so the
/// section must contain at least one: a 3-byte-payload vendor-specific block (0x7E).
pub fn displayid_hmd_block(primary_use: u8) -> [u8; EDID_BLOCK] {
    let mut b = [0u8; EDID_BLOCK];
    b[0] = DISPLAYID_EXT_TAG;
    // data block: tag 0x7E (vendor specific), revision 0, payload 3, OUI 00:00:00
    let data: [u8; 6] = [0x7E, 0x00, 0x03, 0x00, 0x00, 0x00];
    let sec = 1;
    b[sec] = DISPLAYID_VER_20;
    b[sec + 1] = data.len() as u8; // bytes of data blocks in this section
    b[sec + 2] = primary_use;
    b[sec + 3] = 0; // extension count
    b[sec + 4..sec + 4 + data.len()].copy_from_slice(&data);
    let end = sec + 4 + data.len(); // section checksum position
    let s = b[sec..end].iter().fold(0u8, |a, &x| a.wrapping_add(x));
    b[end] = 0u8.wrapping_sub(s);
    b[EDID_BLOCK - 1] = checksum_byte(&b);
    b
}

/// Does this EDID name an XREAL product (its monitor name descriptor, "XREAL 1S")?
pub fn names_xreal(edid: &[u8]) -> bool {
    edid.windows(5).any(|w| w == b"XREAL")
}

/// Return `edid` with a DisplayID HMD block appended (no-op if already HMD).
pub fn make_non_desktop(edid: &[u8], primary_use: u8) -> Result<Vec<u8>, EdidError> {
    validate(edid)?;
    if is_hmd(edid) {
        return Ok(edid.to_vec());
    }
    let n_ext = edid[126];
    if n_ext >= 254 {
        return Err(EdidError::TooManyExtensions);
    }
    let mut out = edid.to_vec();
    out[126] = n_ext + 1;
    let c = checksum_byte(&out[..EDID_BLOCK]);
    out[127] = c;
    out.extend_from_slice(&displayid_hmd_block(primary_use));
    validate(&out)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real XREAL 1S EDID (16:10 mode; read from /sys/class/drm/card1-DP-2/edid, 2026-12-02), as hex
    /// so the fixture travels in a text patch.
    const XREAL_1S_HEX: &str = "00ffffffffffff00364702410000000028230104a5100a7806e2f5a754499923\
        10505400000001010101010101010101010101010101d25a80a070b02a403020\
        360080b07400001e8c3c80a070b02a403020360080b07400001e187980a070b0\
        2a403020360080b07400001e000000fc00585245414c2031530a20202020011c\
        020304000357801871382d40582c450080387400001e023a801871382d40582c\
        450080387400001e0474801871382d40582c450080387400001e000000000000\
        0000000000000000000000000000000000000000000000000000000000000000\
        00000000000000000000000000000000000000000000000000000000000000a6";

    fn xreal_1s() -> Vec<u8> {
        let h = XREAL_1S_HEX.as_bytes();
        (0..h.len() / 2).map(|i| u8::from_str_radix(std::str::from_utf8(&h[2 * i..2 * i + 2]).unwrap(), 16).unwrap()).collect()
    }

    #[test]
    fn original_is_valid_and_not_hmd() {
        let x = xreal_1s();
        assert_eq!(x.len(), 256);
        validate(&x).unwrap();
        assert!(!is_hmd(&x));
        assert!(names_xreal(&x));
    }

    #[test]
    fn patch_appends_valid_hmd_block() {
        let x = xreal_1s();
        let p = make_non_desktop(&x, PRIMARY_USE_HMD_AR).unwrap();
        assert_eq!(p.len(), 384);
        validate(&p).unwrap();
        assert!(is_hmd(&p));
        // timings & identity untouched
        assert_eq!(&p[..126], &x[..126]);
        assert_eq!(&p[128..256], &x[128..256]);
        // DisplayID section checksum (kernel validate_displayid: bytes+5 sum to 0)
        let blk = &p[256..];
        let n = blk[2] as usize + 5;
        assert_eq!(blk[1..1 + n].iter().fold(0u8, |a, &x| a.wrapping_add(x)), 0);
        // idempotent
        assert_eq!(make_non_desktop(&p, PRIMARY_USE_HMD_AR).unwrap(), p);
    }

    #[test]
    fn rejects_garbage() {
        assert!(make_non_desktop(&[0u8; 100], 8).is_err());
        assert!(!is_hmd(&[0u8; 130])); // truncated extension must not panic
        let mut bad = xreal_1s();
        bad[20] ^= 1;
        assert_eq!(validate(&bad), Err(EdidError::BadChecksum(0)));
    }
}
