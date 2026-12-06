//! Head tracking, ported from xreal-spaces (`OrientationESKF.swift`, `HeadTracker.swift`), world mode
//! only (no car mode, no Mahony fallback).
//!
//! Error-state Kalman filter on attitude + gyro bias with XREAL's own gating (400-sample variance
//! windows: full gravity update when quiet, yaw-free one while moving, none above), rest detection by
//! tremor spectrum for bias updates, the factory gyro-offset-vs-temperature table, and the displays'
//! factory mount. Render axes: x right, y up, z back; orientation is head -> world.

use glam::{DQuat, DVec3};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

const UP: DVec3 = DVec3::Y;
const FORWARD: DVec3 = DVec3::NEG_Z;
const G: f64 = 9.80665;
const DEG: f64 = std::f64::consts::PI / 180.0;

/// XREAL 1S raw frame (x right, y down, z forward) to render frame: 180° about x, gyro and accel alike.
#[inline]
fn axis_map(v: [f32; 3]) -> DVec3 {
    DVec3::new(v[0] as f64, -(v[1] as f64), -(v[2] as f64))
}

#[inline]
fn axis_map_f64(v: [f64; 3]) -> DVec3 {
    DVec3::new(v[0], -v[1], -v[2])
}

#[inline]
fn axis_angle(v: DVec3) -> DQuat {
    let a2 = v.length_squared();
    if a2 > 1e-24 {
        let a = a2.sqrt();
        DQuat::from_axis_angle(v / a, a)
    } else {
        DQuat::IDENTITY
    }
}

type M3 = [[f64; 3]; 3];

#[inline]
fn skew(v: DVec3) -> M3 {
    [[0.0, -v.z, v.y], [v.z, 0.0, -v.x], [-v.y, v.x, 0.0]]
}

#[inline]
fn mul3(a: &M3, b: &M3) -> M3 {
    let mut c = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            c[i][j] = a[i][0] * b[0][j] + a[i][1] * b[1][j] + a[i][2] * b[2][j];
        }
    }
    c
}

/// `a * b^T`
#[inline]
fn mul3_t(a: &M3, b: &M3) -> M3 {
    let mut c = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            c[i][j] = a[i][0] * b[j][0] + a[i][1] * b[j][1] + a[i][2] * b[j][2];
        }
    }
    c
}

#[inline]
fn mul3_vec(a: &M3, v: DVec3) -> DVec3 {
    DVec3::new(
        a[0][0] * v.x + a[0][1] * v.y + a[0][2] * v.z,
        a[1][0] * v.x + a[1][1] * v.y + a[1][2] * v.z,
        a[2][0] * v.x + a[2][1] * v.y + a[2][2] * v.z,
    )
}

#[inline]
fn symmetrize3(a: &M3) -> M3 {
    let mut s = *a;
    let m01 = 0.5 * (a[0][1] + a[1][0]);
    let m02 = 0.5 * (a[0][2] + a[2][0]);
    let m12 = 0.5 * (a[1][2] + a[2][1]);
    s[0][1] = m01;
    s[1][0] = m01;
    s[0][2] = m02;
    s[2][0] = m02;
    s[1][2] = m12;
    s[2][1] = m12;
    s
}

#[inline]
fn inv3(m: M3) -> Option<M3> {
    let [[a, b, c], [d, e, f], [g, h, i]] = m;
    let co = [e * i - f * h, -(d * i - f * g), d * h - e * g];
    let det = a * co[0] + b * co[1] + c * co[2];
    if !det.is_finite() || det.abs() < 1e-18 {
        return None;
    }
    let k = 1.0 / det;
    Some([
        [co[0] * k, -(b * i - c * h) * k, (b * f - c * e) * k],
        [co[1] * k, (a * i - c * g) * k, -(a * f - c * d) * k],
        [co[2] * k, -(a * h - b * g) * k, (a * e - b * d) * k],
    ])
}

#[inline]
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
/// Covariance `P` is stored in symmetric 3x3 blocks `[[p00, p01], [p01^T, p11]]`.
pub struct Eskf {
    cfg: Config,
    pub q: DQuat,
    pub bias: DVec3,
    pub initialized: bool,
    still_for: f64,
    rate_average: DVec3,
    still_update_time: f64,
    still_delay: VecDeque<(DVec3, f64)>,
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
    p00: M3,
    p01: M3,
    p11: M3,
    last_temperature: Option<f64>,
    last_temp_offset: Option<DVec3>,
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
        let mut p00 = [[0.0; 3]; 3];
        let mut p11 = [[0.0; 3]; 3];
        let v0 = 0.02f64.powi(2);
        let v1 = (0.3 * DEG).powi(2);
        for i in 0..3 {
            p00[i][i] = v0;
            p11[i][i] = v1;
        }
        Eskf {
            cfg: Config::default(),
            q: DQuat::IDENTITY,
            bias: DVec3::ZERO,
            initialized: false,
            still_for: 0.0,
            rate_average: DVec3::ZERO,
            still_update_time: 0.0,
            still_delay: VecDeque::with_capacity(1024),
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
            p00,
            p01: [[0.0; 3]; 3],
            p11,
            last_temperature: None,
            last_temp_offset: None,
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
    if !t.is_finite() || table.is_empty() {
        return DVec3::ZERO;
    }
    let first = table[0];
    let last = table[table.len() - 1];
    if table.len() == 1 || t <= first.0 {
        return first.1;
    }
    if t >= last.0 {
        return last.1;
    }
    let mut i = 1;
    while i + 1 < table.len() && table[i].0 < t {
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
            self.g_sum += g;
            self.g_sq += g * g;
            self.a_sum += a;
            self.a_sq += a * a;
        } else {
            let (og, oa) = (self.g_win[self.win_at], self.a_win[self.win_at]);
            self.g_win[self.win_at] = g;
            self.a_win[self.win_at] = a;
            self.win_at += 1;
            if self.win_at == WINDOW {
                // Recompute once every 400 samples to prevent floating-point drift over long sessions.
                self.win_at = 0;
                let (mut gs, mut gq, mut as_, mut aq) = (DVec3::ZERO, DVec3::ZERO, DVec3::ZERO, DVec3::ZERO);
                for (&gv, &av) in self.g_win.iter().zip(&self.a_win) {
                    gs += gv;
                    gq += gv * gv;
                    as_ += av;
                    aq += av * av;
                }
                self.g_sum = gs;
                self.g_sq = gq;
                self.a_sum = as_;
                self.a_sq = aq;
            } else {
                self.g_sum += g - og;
                self.g_sq += g * g - og * og;
                self.a_sum += a - oa;
                self.a_sq += a * a - oa * oa;
            }
        }
        if self.g_win.len() != WINDOW {
            return None;
        }
        let inv_c = 1.0 / WINDOW as f64;
        let gm = self.g_sum * inv_c;
        let am = self.a_sum * inv_c;
        let gv = self.g_sq * inv_c - gm * gm;
        let av = self.a_sq * inv_c - am * am;
        Some((gv.max_element().max(0.0), av.max_element().max(0.0)))
    }

    /// One sample: gyro rad/s and specific force m/s² (render frame), temperature °C.
    pub fn update(&mut self, gyro: DVec3, accel: DVec3, dt: f64, temperature: Option<f64>) {
        if !gyro.is_finite() || !accel.is_finite() || !dt.is_finite() {
            return;
        }
        let temperature = temperature.filter(|t| t.is_finite());
        let an = accel.length();
        if !self.initialized {
            if an <= 1.0 {
                return;
            }
            self.q = DQuat::from_rotation_arc(accel / an, UP);
            self.initialized = true;
            self.last_temperature = temperature;
            self.last_temp_offset = temperature
                .filter(|_| !self.temperature_table.is_empty())
                .map(|t| interpolate(&self.temperature_table, t));
            return;
        }
        if !(dt > 0.0 && dt < 0.1) {
            return;
        }
        // The factory table's change of offset with temperature since the last sample.
        if let Some(t) = temperature {
            if !self.temperature_table.is_empty() && self.last_temperature != Some(t) {
                let cur = interpolate(&self.temperature_table, t);
                if let Some(prev) = self.last_temp_offset {
                    self.bias += cur - prev;
                } else if let Some(lt) = self.last_temperature {
                    self.bias += cur - interpolate(&self.temperature_table, lt);
                }
                self.last_temp_offset = Some(cur);
            }
            self.last_temperature = Some(t);
        }

        // ---- Predict (3x3 block-sparse: F = [[A, -dt*I], [0, I]]) ----
        let w = gyro - self.bias;
        self.q = (self.q * axis_angle(w * dt)).normalize();
        let wx = skew(w);
        let a = [
            [1.0 - wx[0][0] * dt, -wx[0][1] * dt, -wx[0][2] * dt],
            [-wx[1][0] * dt, 1.0 - wx[1][1] * dt, -wx[1][2] * dt],
            [-wx[2][0] * dt, -wx[2][1] * dt, 1.0 - wx[2][2] * dt],
        ];
        // A * P00 * A^T - dt * (A * P01 + (A * P01)^T) + dt^2 * P11
        let ap00 = mul3(&a, &self.p00);
        let ap00at = mul3_t(&ap00, &a);
        let ap01 = mul3(&a, &self.p01);
        let dt2 = dt * dt;
        let qg = self.cfg.gyro_noise_density.powi(2) * dt;
        let qb = self.cfg.bias_random_walk.powi(2) * dt;

        let mut np00 = [[0.0; 3]; 3];
        let mut np01 = [[0.0; 3]; 3];
        for r in 0..3 {
            for c in 0..3 {
                np00[r][c] = ap00at[r][c] - dt * (ap01[r][c] + ap01[c][r]) + dt2 * self.p11[r][c];
                np01[r][c] = ap01[r][c] - dt * self.p11[r][c];
            }
            np00[r][r] += qg;
            self.p11[r][r] += qb;
        }
        self.p00 = symmetrize3(&np00);
        self.p01 = np01;

        // ---- Rest detection & bias measurement ----
        let accel_calm = (an - G).abs() < 0.3;
        self.rate_average += (w - self.rate_average) * (dt / self.cfg.still_rate_tau).min(1.0);
        let dev = (w - self.rate_average).length_squared();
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
        let floor = if self.noise_floor.is_finite() { self.noise_floor } else { 0.0 };
        let quiet = self.jitter_rms < self.cfg.rest_jitter_minimum.max(self.cfg.rest_jitter_factor * floor);
        let low_tremor = self.high_ms <= 0.0
            || self.band_ms < (0.35 * 0.35) * self.high_ms
            || self.band_ms < (0.1 * DEG) * (0.1 * DEG);
        let resting = self.run_time > 1.0 && quiet && low_tremor;
        let gate = if self.bias_measured { self.cfg.still_gate } else { self.cfg.still_gate.max(0.05) };
        if accel_calm && resting && self.rate_average.length_squared() < gate * gate {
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
        // All eligible samples drained in one tick share constant bias + isotropic noise, so combining
        // them into one equivalent update (mean z, noise^2 / count) avoids a 500x Kalman burst.
        let mut batch_g = DVec3::ZERO;
        let mut batch_n = 0u32;
        while self.still_for >= self.cfg.still_time + STILL_LOOK_AHEAD && self.still_delay_time > STILL_LOOK_AHEAD {
            let Some((g, odt)) = self.still_delay.pop_front() else { break };
            self.still_delay_time -= odt;
            batch_g += g;
            batch_n += 1;
            self.still_update_time += odt;
            if self.still_update_time >= 0.5 {
                self.bias_measured = true;
            }
        }
        if batch_n > 0 {
            let mean_g = batch_g / batch_n as f64;
            let eff_noise = self.cfg.still_noise.powi(2) / batch_n as f64;
            self.kalman_bias(mean_g - self.bias, eff_noise);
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
            // A gravity update never turns the view about up.
            self.kalman_gravity(z - h, h, sigma * sigma, self.cfg.max_correction_rate * dt);
        }
    }

    /// Block-sparse Joseph-form Kalman update for bias-only measurement: `H = [0, I]`, `K = [0; K1]`.
    fn kalman_bias(&mut self, r: DVec3, noise: f64) {
        let mut s = self.p11;
        for (i, row) in s.iter_mut().enumerate() {
            row[i] += noise;
        }
        let Some(si) = inv3(s) else { return };
        let k1 = mul3(&self.p11, &si);
        let dx1 = mul3_vec(&k1, r);

        // M = I - K1; Joseph form: P00 unchanged, P01 <- P01 * M^T, P11 <- M * P11 * M^T + noise * K1 * K1^T
        let mut m = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                m[i][j] = -k1[i][j];
            }
            m[i][i] += 1.0;
        }
        let np01 = mul3_t(&self.p01, &m);
        let mp11 = mul3(&m, &self.p11);
        let mut np11 = mul3_t(&mp11, &m);
        let k1k1t = mul3_t(&k1, &k1);
        for i in 0..3 {
            for j in 0..3 {
                np11[i][j] += noise * k1k1t[i][j];
            }
        }
        self.p01 = np01;
        self.p11 = symmetrize3(&np11);
        self.bias += dx1;
    }

    /// Block-sparse Joseph-form Kalman update for gravity measurement: `H = [skew(h), 0]`, yaw stripped.
    fn kalman_gravity(&mut self, r: DVec3, h: DVec3, noise: f64, max_step: f64) {
        let hx = skew(h);
        // P H^T = [P00 * Hx^T; P01^T * Hx^T]
        let p00_ht = mul3_t(&self.p00, &hx);
        let p10_ht = {
            // P01^T * Hx^T = (Hx * P01)^T; compute directly with hx^T = -hx
            let mut m = [[0.0; 3]; 3];
            for i in 0..3 {
                for j in 0..3 {
                    m[i][j] = self.p01[0][i] * hx[j][0] + self.p01[1][i] * hx[j][1] + self.p01[2][i] * hx[j][2];
                }
            }
            m
        };
        let mut s = mul3(&hx, &p00_ht);
        for (i, row) in s.iter_mut().enumerate() {
            row[i] += noise;
        }
        let Some(si) = inv3(s) else { return };
        let mut k0 = mul3(&p00_ht, &si);
        let k1 = mul3(&p10_ht, &si);

        // Strip yaw component (along body-frame up `h`) from each column of K0.
        for j in 0..3 {
            let col = DVec3::new(k0[0][j], k0[1][j], k0[2][j]);
            let pr = col - h * col.dot(h);
            k0[0][j] = pr.x;
            k0[1][j] = pr.y;
            k0[2][j] = pr.z;
        }

        let mut dx0 = mul3_vec(&k0, r);
        let mut dx1 = mul3_vec(&k1, r);
        let step2 = dx0.length_squared();
        if step2 > max_step * max_step && step2 > 0.0 {
            let f = max_step / step2.sqrt();
            dx0 *= f;
            dx1 *= f;
        }

        // I - K H = [[A, 0], [B, I]] where A = I - K0*Hx, B = -K1*Hx
        let k0_hx = mul3(&k0, &hx);
        let k1_hx = mul3(&k1, &hx);
        let mut a = [[0.0; 3]; 3];
        let mut b = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                a[i][j] = -k0_hx[i][j];
                b[i][j] = -k1_hx[i][j];
            }
            a[i][i] += 1.0;
        }

        // T = (I - K H) * P
        let t00 = mul3(&a, &self.p00);
        let t01 = mul3(&a, &self.p01);
        let bp00 = mul3(&b, &self.p00);
        let bp01 = mul3(&b, &self.p01);
        let mut t10 = [[0.0; 3]; 3];
        let mut t11 = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                t10[i][j] = bp00[i][j] + self.p01[j][i];
                t11[i][j] = bp01[i][j] + self.p11[i][j];
            }
        }

        // P <- T * (I - K H)^T + noise * K * K^T
        let mut np00 = mul3_t(&t00, &a);
        let t00_bt = mul3_t(&t00, &b);
        let t10_bt = mul3_t(&t10, &b);
        let k0k0t = mul3_t(&k0, &k0);
        let k0k1t = mul3_t(&k0, &k1);
        let k1k1t = mul3_t(&k1, &k1);

        let mut np01 = [[0.0; 3]; 3];
        let mut np11 = [[0.0; 3]; 3];
        for i in 0..3 {
            for j in 0..3 {
                np00[i][j] += noise * k0k0t[i][j];
                np01[i][j] = t00_bt[i][j] + t01[i][j] + noise * k0k1t[i][j];
                np11[i][j] = t10_bt[i][j] + t11[i][j] + noise * k1k1t[i][j];
            }
        }
        self.p00 = symmetrize3(&np00);
        self.p01 = np01;
        self.p11 = symmetrize3(&np11);
        self.q = (self.q * axis_angle(dx0)).normalize();
        self.bias += dx1;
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

struct Inner {
    eskf: Eskf,
    last_ts: Option<u64>,
    reference_inv: DQuat,
    recentered_once: bool,
    display_mount: DQuat,
    display_mount_inv: DQuat,
    rate: DVec3,
    accel: DVec3,
    samples: u64,
}

#[derive(Clone, Copy)]
struct Snapshot {
    current: HeadPose,
    last_host: f64,
    ready: bool,
    samples: u64,
    bias_measured: bool,
    bias_deg: DVec3,
}

/// Thread-safe: IMU samples in, recentered head pose out.
/// ESKF updates run under `inner`, while render-thread readers only touch the tiny `snap` lock.
pub struct HeadTracker {
    inner: Mutex<Inner>,
    snap: Mutex<Snapshot>,
    needs_recenter: AtomicBool,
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
        let current = HeadPose {
            orientation: DQuat::IDENTITY,
            angular_velocity: DVec3::ZERO,
            angular_acceleration: DVec3::ZERO,
        };
        HeadTracker {
            inner: Mutex::new(Inner {
                eskf: Eskf::default(),
                last_ts: None,
                reference_inv: DQuat::IDENTITY,
                recentered_once: false,
                display_mount: DQuat::IDENTITY,
                display_mount_inv: DQuat::IDENTITY,
                rate: DVec3::ZERO,
                accel: DVec3::ZERO,
                samples: 0,
            }),
            snap: Mutex::new(Snapshot {
                current,
                last_host: 0.0,
                ready: false,
                samples: 0,
                bias_measured: false,
                bias_deg: DVec3::ZERO,
            }),
            needs_recenter: AtomicBool::new(true),
        }
    }
}

impl HeadTracker {
    /// Ingests one IMU sample and returns `(latest_orientation, ready)` directly (no second lock).
    pub fn ingest(&self, smp: &crate::imu::Sample, host_time: f64) -> (DQuat, bool) {
        let mut guard = self.inner.lock().unwrap();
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
        let rate = s.display_mount_inv * w;
        if s.eskf.initialized && self.needs_recenter.swap(false, Ordering::AcqRel) {
            let head_yaw = yaw_of(base);
            s.reference_inv = DQuat::from_axis_angle(UP, -head_yaw);
            s.recentered_once = true;
        }
        let oriented = (s.reference_inv * base).normalize();
        let prev = s.rate;
        s.rate += (rate - s.rate) * (dt / RATE_TAU).min(1.0);
        let raw_accel = (s.rate - prev) / dt;
        s.accel += (raw_accel - s.accel) * (dt / ACCEL_TAU).min(1.0);
        let current = HeadPose { orientation: oriented, angular_velocity: s.rate, angular_acceleration: s.accel };
        s.samples += 1;
        let ready = s.eskf.initialized && s.recentered_once && !self.needs_recenter.load(Ordering::Relaxed);
        let next_snap = Snapshot {
            current,
            last_host: host_time,
            ready,
            samples: s.samples,
            bias_measured: s.eskf.bias_measured,
            bias_deg: s.eskf.bias / DEG,
        };
        drop(guard);
        *self.snap.lock().unwrap() = next_snap;
        (oriented, ready)
    }

    /// The displays' rotation relative to the motion sensor (render axes), from the factory calibration.
    pub fn set_factory_mount(&self, q: DQuat) {
        let mut s = self.inner.lock().unwrap();
        let norm = q.normalize();
        s.display_mount = norm;
        s.display_mount_inv = norm.inverse();
    }

    /// Factory rotation (x y z w, display -> IMU, camera axes x right, y down, z forward) in render axes:
    /// conjugated by the half turn about x, i.e. y and z negated.
    pub fn render_mount(d: [f64; 4]) -> DQuat {
        DQuat::from_xyzw(d[0], -d[1], -d[2], d[3]).normalize()
    }

    /// The factory gyro offset table (sensor axes, rad/s).
    pub fn set_temperature_table(&self, rows: &[(f64, [f64; 3])]) {
        let table = rows.iter().map(|(t, b)| (*t, axis_map_f64(*b))).collect();
        let mut s = self.inner.lock().unwrap();
        s.eskf.temperature_table = table;
        s.eskf.last_temp_offset = None;
    }

    /// Straight ahead = where you look now (yaw only, the horizon stays level).
    pub fn recenter(&self) {
        self.needs_recenter.store(true, Ordering::Release);
    }

    /// Pose predicted for `target` (host seconds), horizon capped at 60 ms.
    pub fn predicted(&self, target: f64) -> DQuat {
        let s = *self.snap.lock().unwrap();
        let horizon = (target - s.last_host).clamp(0.0, MAX_PREDICTION);
        s.current.predicted(horizon)
    }

    /// The newest orientation (unpredicted) and whether tracking has started. Streamed per IMU sample.
    pub fn latest(&self) -> (DQuat, bool) {
        let s = *self.snap.lock().unwrap();
        (s.current.orientation, s.ready && !self.needs_recenter.load(Ordering::Relaxed))
    }

    /// (samples so far, bias measured from a rest, bias °/s)
    pub fn stats(&self) -> (u64, bool, DVec3) {
        let s = *self.snap.lock().unwrap();
        (s.samples, s.bias_measured, s.bias_deg)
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
    fn ignores_nan_samples() {
        let tr = HeadTracker::default();
        for i in 0..100u64 {
            tr.ingest(&still(i * 1_000_000), i as f64 * 0.001);
        }
        let bad = Sample {
            timestamp_ns: 100_000_000,
            gyro: [f32::NAN, 0.0, 0.0],
            accel: [0.0, -9.80665, 0.0],
            temperature_c: f32::NAN,
        };
        let (q, _) = tr.ingest(&bad, 0.100);
        assert!(q.is_finite());
        assert_eq!(interpolate(&[(20.0, DVec3::X)], f64::NAN), DVec3::ZERO);
    }

    #[test]
    fn mount_from_display_pitch() {
        let h = 13.0 * DEG / 2.0;
        let q = HeadTracker::render_mount([h.sin(), 0.0, 0.0, h.cos()]);
        let f = q * FORWARD;
        assert!((f.y.asin().abs() / DEG - 13.0).abs() < 1e-6);
    }
}
