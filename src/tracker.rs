//! Head tracking, ported from xreal-spaces (`OrientationESKF.swift`, `HeadTracker.swift`), world mode
//! only (no car mode, no Mahony fallback).
//!
//! Error-state Kalman filter on attitude + gyro bias with XREAL's own gating (400-sample variance
//! windows: full gravity update when quiet, yaw-free one while moving, none above), rest detection by
//! tremor spectrum for bias updates, the factory gyro-offset-vs-temperature table, and the displays'
//! factory mount. Render axes: x right, y up, z back; orientation is head -> world.

use glam::{DQuat, DVec3};
use std::sync::Mutex;

const UP: DVec3 = DVec3::Y;
const FORWARD: DVec3 = DVec3::NEG_Z;
const G: f64 = 9.80665;
const DEG: f64 = std::f64::consts::PI / 180.0;

/// XREAL 1S raw frame (x right, y down, z forward) to render frame: 180° about x, gyro and accel alike.
fn axis_map(v: [f32; 3]) -> DVec3 {
    DVec3::new(v[0] as f64, -(v[1] as f64), -(v[2] as f64))
}

fn axis_angle(v: DVec3) -> DQuat {
    let a = v.length();
    if a > 1e-12 {
        DQuat::from_axis_angle(v / a, a)
    } else {
        DQuat::IDENTITY
    }
}

type M6 = [f64; 36];

fn skew(v: DVec3) -> [[f64; 3]; 3] {
    [[0.0, -v.z, v.y], [v.z, 0.0, -v.x], [-v.y, v.x, 0.0]]
}
fn mul6(a: &M6, b: &M6) -> M6 {
    let mut c = [0.0; 36];
    for i in 0..6 {
        for k in 0..6 {
            let x = a[i * 6 + k];
            if x == 0.0 {
                continue;
            }
            for j in 0..6 {
                c[i * 6 + j] += x * b[k * 6 + j];
            }
        }
    }
    c
}
fn transpose6(a: &M6) -> M6 {
    let mut t = [0.0; 36];
    for i in 0..6 {
        for j in 0..6 {
            t[j * 6 + i] = a[i * 6 + j];
        }
    }
    t
}
fn symmetrize6(a: &M6) -> M6 {
    let mut s = *a;
    for i in 0..6 {
        for j in i + 1..6 {
            let m = (a[i * 6 + j] + a[j * 6 + i]) / 2.0;
            s[i * 6 + j] = m;
            s[j * 6 + i] = m;
        }
    }
    s
}
fn inv3(m: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let [[a, b, c], [d, e, f], [g, h, i]] = m;
    let co = [e * i - f * h, -(d * i - f * g), d * h - e * g];
    let det = a * co[0] + b * co[1] + c * co[2];
    let k = 1.0 / det;
    [
        [co[0] * k, -(b * i - c * h) * k, (b * f - c * e) * k],
        [co[1] * k, (a * i - c * g) * k, -(a * f - c * d) * k],
        [co[2] * k, -(a * h - b * g) * k, (a * e - b * d) * k],
    ]
}
fn low_pass_alpha(dt: f64, hz: f64) -> f64 {
    let x = dt * 2.0 * std::f64::consts::PI * hz;
    (x / (1.0 + x)).min(1.0)
}

struct Config {
    gyro_noise_density: f64,
    bias_random_walk: f64,
    still_gate: f64,
    still_time: f64,
    still_noise: f64,
    still_rate_tau: f64,
    rest_jitter_minimum: f64,
    rest_jitter_factor: f64,
    max_correction_rate: f64,
    quiet_gyro_var: f64,
    quiet_accel_var: f64,
    moving_gyro_var: f64,
    moving_accel_var: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            gyro_noise_density: 0.01 * DEG,
            bias_random_walk: 0.0005 * DEG,
            still_gate: 0.5 * DEG,
            still_time: 0.5,
            still_noise: 0.2 * DEG,
            still_rate_tau: 0.05,
            rest_jitter_minimum: 0.4 * DEG,
            rest_jitter_factor: 1.6,
            max_correction_rate: 0.3 * DEG,
            quiet_gyro_var: 0.003,
            quiet_accel_var: 0.01,
            moving_gyro_var: 0.1,
            moving_accel_var: 1.0,
        }
    }
}

const WINDOW: usize = 400;
const STILL_LOOK_AHEAD: f64 = 0.3;

/// Error-state Kalman filter: orientation `q` (body -> world) and gyro bias `bias` (body, rad/s).
pub struct Eskf {
    cfg: Config,
    pub q: DQuat,
    pub bias: DVec3,
    pub initialized: bool,
    still_for: f64,
    rate_average: DVec3,
    still_update_time: f64,
    still_delay: std::collections::VecDeque<(DVec3, f64)>,
    still_delay_time: f64,
    jitter_rms: f64,
    noise_floor: f64,
    run_time: f64,
    bp_low: DVec3,
    bp_high: DVec3,
    hf_low: DVec3,
    band_ms: f64,
    high_ms: f64,
    pub bias_measured: bool,
    p: M6,
    last_temperature: Option<f64>,
    /// Factory gyro offset vs temperature (render axes, sorted). Only its changes are used.
    pub temperature_table: Vec<(f64, DVec3)>,
    g_win: Vec<DVec3>,
    a_win: Vec<DVec3>,
    win_at: usize,
    g_sum: DVec3,
    g_sq: DVec3,
    a_sum: DVec3,
    a_sq: DVec3,
}

impl Default for Eskf {
    fn default() -> Self {
        let mut p = [0.0; 36];
        for i in 0..3 {
            p[i * 6 + i] = 0.02f64.powi(2);
        }
        for i in 3..6 {
            p[i * 6 + i] = (0.3 * DEG).powi(2);
        }
        Eskf {
            cfg: Config::default(),
            q: DQuat::IDENTITY,
            bias: DVec3::ZERO,
            initialized: false,
            still_for: 0.0,
            rate_average: DVec3::ZERO,
            still_update_time: 0.0,
            still_delay: Default::default(),
            still_delay_time: 0.0,
            jitter_rms: 0.0,
            noise_floor: f64::INFINITY,
            run_time: 0.0,
            bp_low: DVec3::ZERO,
            bp_high: DVec3::ZERO,
            hf_low: DVec3::ZERO,
            band_ms: 0.0,
            high_ms: 0.0,
            bias_measured: false,
            p,
            last_temperature: None,
            temperature_table: vec![],
            g_win: Vec::with_capacity(WINDOW),
            a_win: Vec::with_capacity(WINDOW),
            win_at: 0,
            g_sum: DVec3::ZERO,
            g_sq: DVec3::ZERO,
            a_sum: DVec3::ZERO,
            a_sq: DVec3::ZERO,
        }
    }
}

fn interpolate(table: &[(f64, DVec3)], t: f64) -> DVec3 {
    let (Some(first), Some(last)) = (table.first(), table.last()) else { return DVec3::ZERO };
    if t <= first.0 {
        return first.1;
    }
    if t >= last.0 {
        return last.1;
    }
    let mut i = 1;
    while table[i].0 < t {
        i += 1;
    }
    let (a, b) = (table[i - 1], table[i]);
    let x = (t - a.0) / (b.0 - a.0).max(1e-9);
    a.1 + (b.1 - a.1) * x
}

impl Eskf {
    fn add_to_windows(&mut self, g: DVec3, a: DVec3) -> Option<(f64, f64)> {
        if self.g_win.len() < WINDOW {
            self.g_win.push(g);
            self.a_win.push(a);
        } else {
            let (og, oa) = (self.g_win[self.win_at], self.a_win[self.win_at]);
            self.g_sum -= og;
            self.g_sq -= og * og;
            self.a_sum -= oa;
            self.a_sq -= oa * oa;
            self.g_win[self.win_at] = g;
            self.a_win[self.win_at] = a;
            self.win_at = (self.win_at + 1) % WINDOW;
        }
        self.g_sum += g;
        self.g_sq += g * g;
        self.a_sum += a;
        self.a_sq += a * a;
        if self.g_win.len() != WINDOW {
            return None;
        }
        let c = WINDOW as f64;
        let gv = self.g_sq / c - (self.g_sum / c) * (self.g_sum / c);
        let av = self.a_sq / c - (self.a_sum / c) * (self.a_sum / c);
        Some((gv.max_element().max(0.0), av.max_element().max(0.0)))
    }

    /// One sample: gyro rad/s and specific force m/s² (render frame), temperature °C.
    pub fn update(&mut self, gyro: DVec3, accel: DVec3, dt: f64, temperature: Option<f64>) {
        let an = accel.length();
        if !self.initialized {
            if an <= 1.0 {
                return;
            }
            self.q = DQuat::from_rotation_arc(accel / an, UP);
            self.initialized = true;
            self.last_temperature = temperature;
            return;
        }
        if !(dt > 0.0 && dt < 0.1) {
            return;
        }
        // The factory table's change of offset with temperature since the last sample.
        if let (Some(t), Some(lt)) = (temperature, self.last_temperature) {
            if !self.temperature_table.is_empty() {
                self.bias += interpolate(&self.temperature_table, t) - interpolate(&self.temperature_table, lt);
            }
        }
        if temperature.is_some() {
            self.last_temperature = temperature;
        }

        // ---- Predict ----
        let w = gyro - self.bias;
        self.q = (self.q * axis_angle(w * dt)).normalize();
        let mut f = [0.0; 36];
        for i in 0..6 {
            f[i * 6 + i] = 1.0;
        }
        let wx = skew(w);
        for r in 0..3 {
            for c in 0..3 {
                f[r * 6 + c] -= wx[r][c] * dt;
            }
        }
        for i in 0..3 {
            f[i * 6 + i + 3] = -dt;
        }
        self.p = mul6(&mul6(&f, &self.p), &transpose6(&f));
        let qg = self.cfg.gyro_noise_density.powi(2) * dt;
        let qb = self.cfg.bias_random_walk.powi(2) * dt;
        for i in 0..3 {
            self.p[i * 6 + i] += qg;
            self.p[(i + 3) * 6 + i + 3] += qb;
        }

        // ---- Rest detection & bias measurement ----
        let w_rest = gyro - self.bias;
        let accel_calm = (an - G).abs() < 0.3;
        self.rate_average += (w_rest - self.rate_average) * (dt / self.cfg.still_rate_tau).min(1.0);
        let dev = (w_rest - self.rate_average).length_squared();
        let j2 = self.jitter_rms * self.jitter_rms;
        self.jitter_rms = (j2 + (dev - j2) * (dt / 0.1).min(1.0)).max(0.0).sqrt();
        self.run_time += dt;
        if self.run_time > 1.0 {
            self.noise_floor = if self.jitter_rms < self.noise_floor {
                self.jitter_rms
            } else {
                self.noise_floor + (self.jitter_rms - self.noise_floor) * (dt / 600.0).min(1.0)
            };
        }
        self.bp_low += (gyro - self.bp_low) * low_pass_alpha(dt, 4.0);
        self.bp_high += (gyro - self.bp_high) * low_pass_alpha(dt, 15.0);
        self.hf_low += (gyro - self.hf_low) * low_pass_alpha(dt, 100.0);
        let band = self.bp_high - self.bp_low;
        let high = gyro - self.hf_low;
        self.band_ms += (band.length_squared() - self.band_ms) * (dt / 0.3).min(1.0);
        self.high_ms += (high.length_squared() - self.high_ms) * (dt / 0.3).min(1.0);
        let tremor_ratio = if self.high_ms > 0.0 { (self.band_ms / self.high_ms).sqrt() } else { 0.0 };
        let floor = if self.noise_floor.is_finite() { self.noise_floor } else { 0.0 };
        let quiet = self.jitter_rms < self.cfg.rest_jitter_minimum.max(self.cfg.rest_jitter_factor * floor);
        let resting = self.run_time > 1.0 && quiet && (tremor_ratio < 0.35 || self.band_ms.sqrt() < 0.1 * DEG);
        let gate = if self.bias_measured { self.cfg.still_gate } else { self.cfg.still_gate.max(0.05) };
        if accel_calm && resting && self.rate_average.length() < gate {
            self.still_for += dt;
        } else {
            self.still_for = 0.0;
        }
        if self.still_for > 0.0 {
            self.still_delay.push_back((gyro, dt));
            self.still_delay_time += dt;
        } else {
            self.still_delay.clear();
            self.still_delay_time = 0.0;
        }
        // A sample is used once the rest has lasted still_time before it and the look-ahead after it.
        while self.still_for >= self.cfg.still_time + STILL_LOOK_AHEAD && self.still_delay_time > STILL_LOOK_AHEAD {
            let Some((g, odt)) = self.still_delay.pop_front() else { break };
            self.still_delay_time -= odt;
            let r = g - self.bias;
            let mut h = [0.0; 18];
            for i in 0..3 {
                h[i * 6 + 3 + i] = 1.0;
            }
            // Bias only (attitude locked): a rest never turns the view in one step.
            self.kalman(r, &h, self.cfg.still_noise.powi(2), f64::INFINITY, true, false);
            self.still_update_time += odt;
            if self.still_update_time >= 0.5 {
                self.bias_measured = true;
            }
        }
        while self.still_delay_time > self.cfg.still_time + STILL_LOOK_AHEAD + 0.1
            && self.still_for < self.cfg.still_time + STILL_LOOK_AHEAD
        {
            let Some((_, odt)) = self.still_delay.pop_front() else { break };
            self.still_delay_time -= odt;
        }

        // ---- Gravity update, gated as XREAL's filter does ----
        let Some((g_var, a_var)) = self.add_to_windows(gyro, accel) else { return };
        let gated = (g_var < self.cfg.quiet_gyro_var && a_var < self.cfg.quiet_accel_var)
            || (g_var < self.cfg.moving_gyro_var && a_var < self.cfg.moving_accel_var);
        if gated && an > 1.0 {
            let sigma = (0.2 + 5.0 * a_var.sqrt().sqrt()).clamp(0.2, 20.0) / G;
            let z = accel / an;
            let h = self.q.inverse() * UP;
            let r = z - h;
            let hx = skew(h);
            let mut hm = [0.0; 18];
            for row in 0..3 {
                for c in 0..3 {
                    hm[row * 6 + c] = hx[row][c];
                }
            }
            // A gravity update never turns the view about up.
            self.kalman(r, &hm, sigma * sigma, self.cfg.max_correction_rate * dt, false, true);
        }
    }

    /// Kalman update with a 3-row measurement (H 3x6 row-major), isotropic noise.
    fn kalman(&mut self, r: DVec3, h: &[f64; 18], noise: f64, max_step: f64, attitude_locked: bool, strip_yaw: bool) {
        let p = &self.p;
        let mut pht = [0.0; 18]; // 6x3
        for i in 0..6 {
            for j in 0..3 {
                pht[i * 3 + j] = (0..6).map(|k| p[i * 6 + k] * h[j * 6 + k]).sum();
            }
        }
        let mut s = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                s[i][j] = (0..6).map(|k| h[i * 6 + k] * pht[k * 3 + j]).sum::<f64>() + if i == j { noise } else { 0.0 };
            }
        }
        let si = inv3(s);
        let mut k = [0.0; 18]; // 6x3 = PHt * S^-1
        for i in 0..6 {
            for j in 0..3 {
                k[i * 3 + j] = (0..3).map(|m| pht[i * 3 + m] * si[m][j]).sum();
            }
        }
        if attitude_locked {
            k[..9].fill(0.0);
        }
        if strip_yaw {
            let u = self.q.inverse() * UP;
            for j in 0..3 {
                let col = DVec3::new(k[j], k[3 + j], k[6 + j]);
                let pr = col - u * col.dot(u);
                k[j] = pr.x;
                k[3 + j] = pr.y;
                k[6 + j] = pr.z;
            }
        }
        let mut dx = [0.0; 6];
        for i in 0..6 {
            dx[i] = k[i * 3] * r.x + k[i * 3 + 1] * r.y + k[i * 3 + 2] * r.z;
        }
        let step = (dx[0] * dx[0] + dx[1] * dx[1] + dx[2] * dx[2]).sqrt();
        if step > max_step && step > 0.0 {
            let f = max_step / step;
            dx.iter_mut().for_each(|v| *v *= f);
        }
        let mut ikh = [0.0; 36];
        for i in 0..6 {
            for j in 0..6 {
                ikh[i * 6 + j] = -(k[i * 3] * h[j] + k[i * 3 + 1] * h[6 + j] + k[i * 3 + 2] * h[12 + j]);
            }
            ikh[i * 6 + i] += 1.0;
        }
        if attitude_locked || strip_yaw {
            // Joseph form, valid for a gain that is not the optimal one.
            let mut np = mul6(&mul6(&ikh, &self.p), &transpose6(&ikh));
            for i in 0..6 {
                for j in 0..6 {
                    np[i * 6 + j] += noise * (k[i * 3] * k[j * 3] + k[i * 3 + 1] * k[j * 3 + 1] + k[i * 3 + 2] * k[j * 3 + 2]);
                }
            }
            self.p = np;
        } else {
            self.p = mul6(&ikh, &self.p);
        }
        self.p = symmetrize6(&self.p);
        self.q = (self.q * axis_angle(DVec3::new(dx[0], dx[1], dx[2]))).normalize();
        self.bias += DVec3::new(dx[3], dx[4], dx[5]);
    }
}

#[derive(Clone, Copy)]
pub struct HeadPose {
    pub orientation: DQuat,
    pub angular_velocity: DVec3,
    pub angular_acceleration: DVec3,
}

impl HeadPose {
    /// Constant-acceleration extrapolation `dt` seconds ahead.
    pub fn predicted(&self, dt: f64) -> DQuat {
        if dt <= 0.0 {
            return self.orientation;
        }
        let rot = self.angular_velocity * dt + self.angular_acceleration * (0.5 * dt * dt);
        (self.orientation * axis_angle(rot)).normalize()
    }
}

struct State {
    eskf: Eskf,
    last_ts: Option<u64>,
    last_host: f64,
    reference_yaw: f64,
    needs_recenter: bool,
    display_mount: DQuat,
    rate: DVec3,
    accel: DVec3,
    current: HeadPose,
    samples: u64,
}

/// Thread-safe: IMU samples in, recentered head pose out.
pub struct HeadTracker {
    s: Mutex<State>,
}

const RATE_TAU: f64 = 0.003;
const ACCEL_TAU: f64 = 0.010;
const MAX_PREDICTION: f64 = 0.06;

fn yaw_of(q: DQuat) -> f64 {
    let f = q * FORWARD;
    (-f.x).atan2(-f.z)
}
impl Default for HeadTracker {
    fn default() -> Self {
        HeadTracker {
            s: Mutex::new(State {
                eskf: Eskf::default(),
                last_ts: None,
                last_host: 0.0,
                reference_yaw: 0.0,
                needs_recenter: true,
                display_mount: DQuat::IDENTITY,
                rate: DVec3::ZERO,
                accel: DVec3::ZERO,
                current: HeadPose { orientation: DQuat::IDENTITY, angular_velocity: DVec3::ZERO, angular_acceleration: DVec3::ZERO },
                samples: 0,
            }),
        }
    }
}

impl HeadTracker {
    pub fn ingest(&self, smp: &crate::imu::Sample, host_time: f64) {
        let mut guard = self.s.lock().unwrap();
        let s = &mut *guard;
        let mut dt = match s.last_ts {
            Some(last) if smp.timestamp_ns > last => (smp.timestamp_ns - last) as f64 * 1e-9,
            _ => 0.001,
        };
        if dt <= 0.0 || dt > 0.05 {
            dt = 0.001;
        }
        s.last_ts = Some(smp.timestamp_ns);
        let gyro = axis_map(smp.gyro);
        let accel = axis_map(smp.accel);
        let temp = (smp.temperature_c != 0.0).then_some(smp.temperature_c as f64);
        s.eskf.update(gyro, accel, dt, temp);
        let w = gyro - s.eskf.bias;
        let base = (s.eskf.q * s.display_mount).normalize();
        let rate = s.display_mount.inverse() * w;
        let head_yaw = yaw_of(base);
        if s.needs_recenter && s.eskf.initialized {
            s.reference_yaw = head_yaw;
            s.needs_recenter = false;
        }
        let reference = DQuat::from_axis_angle(UP, s.reference_yaw);
        let oriented = (reference.inverse() * base).normalize();
        let prev = s.rate;
        s.rate += (rate - s.rate) * (dt / RATE_TAU).min(1.0);
        let raw_accel = (s.rate - prev) / dt;
        s.accel += (raw_accel - s.accel) * (dt / ACCEL_TAU).min(1.0);
        s.current = HeadPose { orientation: oriented, angular_velocity: s.rate, angular_acceleration: s.accel };
        s.last_host = host_time;
        s.samples += 1;
    }

    /// The displays' rotation relative to the motion sensor (render axes), from the factory calibration.
    pub fn set_factory_mount(&self, q: DQuat) {
        self.s.lock().unwrap().display_mount = q.normalize();
    }

    /// Factory rotation (x y z w, display -> IMU, camera axes x right, y down, z forward) in render axes:
    /// conjugated by the half turn about x, i.e. y and z negated.
    pub fn render_mount(d: [f64; 4]) -> DQuat {
        DQuat::from_xyzw(d[0], -d[1], -d[2], d[3]).normalize()
    }

    /// The factory gyro offset table (sensor axes, rad/s).
    pub fn set_temperature_table(&self, rows: &[(f64, [f64; 3])]) {
        let table = rows.iter().map(|(t, b)| (*t, axis_map([b[0] as f32, b[1] as f32, b[2] as f32]))).collect();
        self.s.lock().unwrap().eskf.temperature_table = table;
    }

    /// Straight ahead = where you look now (yaw only, the horizon stays level).
    pub fn recenter(&self) {
        self.s.lock().unwrap().needs_recenter = true;
    }

    /// Pose predicted for `target` (host seconds), horizon capped at 60 ms.
    pub fn predicted(&self, target: f64) -> DQuat {
        let s = self.s.lock().unwrap();
        let horizon = (target - s.last_host).clamp(0.0, MAX_PREDICTION);
        s.current.predicted(horizon)
    }

    /// The newest orientation (unpredicted) and whether tracking has started. Streamed per IMU sample.
    pub fn latest(&self) -> (DQuat, bool) {
        let s = self.s.lock().unwrap();
        (s.current.orientation, s.eskf.initialized && !s.needs_recenter)
    }

    /// (samples so far, bias measured from a rest, bias °/s)
    pub fn stats(&self) -> (u64, bool, DVec3) {
        let s = self.s.lock().unwrap();
        (s.samples, s.eskf.bias_measured, s.eskf.bias / DEG)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imu::Sample;

    fn still(t: u64) -> Sample {
        // Worn level and still: raw y (down) reads -g as specific force.
        Sample { timestamp_ns: t, gyro: [0.001, -0.002, 0.0005], accel: [0.0, -9.80665, 0.0], temperature_c: 40.0 }
    }

    #[test]
    fn level_and_still_stays_level() {
        let tr = HeadTracker::default();
        for i in 0..5000u64 {
            tr.ingest(&still(i * 1_000_000), i as f64 * 0.001);
        }
        let (q, ready) = tr.latest();
        assert!(ready);
        let f = q * FORWARD;
        assert!(f.y.abs() < 0.01, "pitched: {f:?}");
        // The bias was learned from the rest (render axes: y and z negated).
        let (_, measured, b) = tr.stats();
        assert!(measured);
        assert!((b.x - 0.001 / DEG).abs() < 0.02 && (b.y - 0.002 / DEG).abs() < 0.02, "bias {b:?}");
    }

    #[test]
    fn turning_left_turns_view_left() {
        let tr = HeadTracker::default();
        for i in 0..1000u64 {
            tr.ingest(&still(i * 1_000_000), i as f64 * 0.001);
        }
        // Raw y is down, so a left turn (about render +y) is negative raw y: 90°/s for 0.5 s.
        for i in 1000..1500u64 {
            let mut s = still(i * 1_000_000);
            s.gyro = [0.0, -(90.0 * DEG) as f32, 0.0];
            tr.ingest(&s, i as f64 * 0.001);
        }
        let (q, _) = tr.latest();
        let yaw = yaw_of(q) / DEG;
        assert!((yaw - 45.0).abs() < 1.5, "yaw {yaw}");
    }

    #[test]
    fn mount_from_display_pitch() {
        let h = 13.0 * DEG / 2.0;
        let q = HeadTracker::render_mount([h.sin(), 0.0, 0.0, h.cos()]);
        let f = q * FORWARD;
        assert!((f.y.asin().abs() / DEG - 13.0).abs() < 1e-6);
    }
}
