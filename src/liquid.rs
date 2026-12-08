//! 液态玻璃：在系统实时模糊之上再叠一层「光学层」，参考 Wisland 的液态胶囊质感。
//!
//! egui 拿不到桌面像素，做不了真正的折射，所以这里用两种近似：
//! - 贴着轮廓的一圈细亮线（外沿 caustic）用描边画，永远清晰；
//! - 内侧几像素宽的柔光带、极淡的冷/暖色散、贴底的厚度阴影，以及跟随光标的
//!   镜面光斑，用逐顶点着色的网格画；采样列按「到边缘的绝对距离」布置，
//!   边缘附近足够密，光带不会被插值成一大片。
//!
//! 动效保持克制：光斑跟着光标沿边沿走，展开/收起时边沿亮度回弹一下，
//! 播放音乐且有光标在岛上时有一道很淡的流光沿边沿流过。静止时
//! [`Liquid::animating`] 为 false，界面可以降到低频刷新。

use eframe::egui::{Color32, Mesh, Pos2, Rect};

/// 光斑沿边沿跟随光标的速度（每秒收敛比例）。
const FOLLOW: f32 = 7.0;
/// 展开/收起带起的回弹衰减速度。
const SWELL_DECAY: f32 = 5.0;
/// 流光相位速度（圈/秒）。
const FLOW: f32 = 0.22;
/// 补密网格的最大行距（逻辑点）；太稀会把竖向的柔光插值成平段。
const ROW_STEP: f32 = 10.0;
/// 贴边的固定采样偏移（逻辑点）：光带只有几像素宽，必须按绝对距离取样。
const EDGE_OFF: [f32; 8] = [0.0, 0.8, 1.6, 2.8, 4.5, 7.0, 10.5, 15.0];
/// 中间区域的采样列数；总列数 = 左右贴边列 + 中间列。
const MID_COLS: usize = 7;
const COLS: usize = EDGE_OFF.len() * 2 + MID_COLS;
/// 行宽小于这个值时整行按比例取样，避免贴边偏移超出圆角末端。
const NARROW_W: f32 = EDGE_OFF[EDGE_OFF.len() - 1] * 2.0 + 18.0;

#[derive(Clone, Copy, Debug, Default)]
pub struct Liquid {
    /// 光斑沿边沿的位置（0..1）与目标位置。
    anchor: f32,
    target: f32,
    /// 光斑强度：光标离开后淡出。
    anchor_a: f32,
    /// 展开/收起带起的回弹（0..1，指数衰减）。
    swell: f32,
    /// 上一次的展开进度，用来发现正在形变。
    last_expand: f32,
    /// 流光相位（0..1）与强度。
    phase: f32,
    shimmer: f32,
}

impl Liquid {
    pub fn new() -> Self {
        Self { anchor: 0.5, target: 0.5, ..Default::default() }
    }

    /// 每帧推进。`anchor` 是光标在边沿方向上的归一化位置（不在岛上传 None），
    /// `expand` 是展开进度 0..1，`playing` 表示要不要起流光。
    pub fn advance(&mut self, dt: f32, expand: f32, anchor: Option<f32>, playing: bool) {
        let dt = dt.clamp(0.0, 0.1);
        match anchor {
            Some(target) => {
                // 首次进入：光斑直接落在光标处，不要从中间飞过来。
                if self.anchor_a < 0.05 {
                    self.anchor = target;
                }
                self.target = target;
                self.anchor += (target - self.anchor) * (dt * FOLLOW).clamp(0.0, 1.0);
                self.anchor_a += (1.0 - self.anchor_a) * (dt * 5.0).clamp(0.0, 1.0);
            }
            None => {
                self.anchor_a += (0.0 - self.anchor_a) * (dt * 6.0).clamp(0.0, 1.0);
                self.anchor += (0.5 - self.anchor) * (dt * FOLLOW * 0.5).clamp(0.0, 1.0);
                self.target = 0.5;
            }
        }
        if self.anchor_a < 0.002 {
            self.anchor_a = 0.0;
        }
        if self.anchor_a > 0.998 {
            self.anchor_a = 1.0;
        }

        // 形变越快，边沿亮度回弹得越明显，像玻璃被挤了一下。
        let speed = ((expand - self.last_expand) / dt.max(1e-3)).abs();
        self.last_expand = expand;
        if speed > 0.35 {
            self.swell = (self.swell + (speed * 0.22).min(0.5)).min(1.0);
        }
        self.swell *= (-dt * SWELL_DECAY).exp();
        if self.swell < 0.002 {
            self.swell = 0.0;
        }

        let want = if playing { 1.0 } else { 0.0 };
        self.shimmer += (want - self.shimmer) * (dt * 3.0).clamp(0.0, 1.0);
        if self.shimmer < 0.004 {
            self.shimmer = 0.0;
        }
        if self.shimmer > 0.996 {
            self.shimmer = 1.0;
        }
        if playing {
            self.phase = (self.phase + dt * FLOW).fract();
        }
    }

    /// 是否还需要连续刷新（功耗闸门）。
    pub fn animating(&self) -> bool {
        (self.anchor - self.target).abs() > 0.0015
            || (self.anchor_a > 0.002 && self.anchor_a < 0.998)
            || self.swell > 0.002
            || self.shimmer > 0.002
    }

    /// 一个顶点在贴边坐标系里的光学颜色。
    ///
    /// `left` / `right` 是到该行左右轮廓的距离，`body` 是贴边坐标系里的外接矩形；
    /// `top_edge` 表示顶边也是可见边缘（悬浮胶囊），刘海贴着屏幕顶时不算；
    /// `swap` 表示岛体是竖着的（左右停靠的胶囊），此时沿边方向是 y。
    pub fn shade(&self, at: Pos2, left: f32, right: f32, body: Rect, top_edge: bool, light: bool, swap: bool) -> Color32 {
        let w = body.width().max(1.0);
        let h = body.height().max(1.0);
        let bottom = (body.bottom() - at.y).max(0.0);
        let mut d = left.min(right).min(bottom);
        if top_edge {
            d = d.min((at.y - body.top()).max(0.0));
        }
        let (u, v) = if swap {
            (((at.y - body.top()) / h).clamp(0.0, 1.0), ((at.x - body.left()) / w).clamp(0.0, 1.0))
        } else {
            (((at.x - body.left()) / w).clamp(0.0, 1.0), ((at.y - body.top()) / h).clamp(0.0, 1.0))
        };

        // 播放时的流光：只调制内侧柔光，外沿亮线保持干净。
        let wave = if self.shimmer > 0.004 {
            1.0 + 0.18 * self.shimmer * (std::f32::consts::TAU * (self.phase - u)).sin()
        } else {
            1.0
        };
        let swell = self.swell;
        let bevel = gauss(d, 3.4 + 1.4 * swell, 2.8 + 0.9 * swell)
            * (if light { 0.13 } else { 0.10 })
            * wave
            * (1.0 + 0.6 * swell);
        let bottom_shadow = gauss(bottom, 1.5, 3.0) * if light { 0.06 } else { 0.12 };
        // 浅色玻璃：亮线内侧压一条极淡的暗环，浅色桌面上轮廓才立得住。
        let dark_ring = if light { gauss(d, 1.4, 1.1) * 0.045 } else { 0.0 };
        let fringe = gauss(d, 2.1, 1.7) * if light { 0.07 } else { 0.05 };
        // 镜面光斑：跟着光标沿边沿走的一小段光。
        let bead = gauss(d, 1.2, 2.2)
            * (-((u - self.anchor) / 0.22).powi(2)).exp()
            * (if light { 0.20 } else { 0.17 })
            * self.anchor_a;
        // 顶部大范围柔光：像从上方照下来的一层薄光，静止时也有一点。
        let sheen = (-(((u - self.anchor) / 0.40).powi(2) + ((v - 0.12) / 0.38).powi(2)) * 1.5).exp()
            * (if light { 0.07 } else { 0.05 })
            * (0.45 + 0.55 * self.anchor_a);

        let mut c = [0.0f32; 3];
        let mut a = 0.0f32;
        over(&mut c, &mut a, [0.0, 0.0, 0.0], bottom_shadow);
        over(&mut c, &mut a, [0.0, 0.0, 0.0], dark_ring);
        over(&mut c, &mut a, [0.95, 0.975, 1.0], bevel);
        let tint = if left < right { [0.62, 0.88, 1.0] } else { [1.0, 0.80, 0.74] };
        over(&mut c, &mut a, tint, fringe);
        over(&mut c, &mut a, [1.0, 1.0, 1.0], bead);
        over(&mut c, &mut a, [1.0, 1.0, 1.0], sheen);
        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        Color32::from_rgba_premultiplied(q(c[0]), q(c[1]), q(c[2]), q(a))
    }
}

/// 逐顶点光学层网格。
///
/// `shade(pos, left, right)` 里 `left/right` 是到该行左右轮廓的距离。相邻两行
/// 用同一套列参数（贴边按绝对偏移、中间按比例），四边形不会错位；窄行自动
/// 退化成整行按比例取样，列数恒定。
pub fn mesh(rows: Vec<(f32, f32, f32)>, shade: &dyn Fn(Pos2, f32, f32) -> Color32) -> Mesh {
    let rows = dense_rows(rows);
    let mut mesh = Mesh::default();
    for w in rows.windows(2) {
        let (ya, la, ra) = w[0];
        let (yb, lb, rb) = w[1];
        let top = columns(la, ra);
        let bottom = columns(lb, rb);
        for i in 0..COLS - 1 {
            let (x0t, x1t, x0b, x1b) = (top[i], top[i + 1], bottom[i], bottom[i + 1]);
            let id = mesh.vertices.len() as u32;
            mesh.colored_vertex(Pos2::new(x0t, ya), shade(Pos2::new(x0t, ya), x0t - la, ra - x0t));
            mesh.colored_vertex(Pos2::new(x1t, ya), shade(Pos2::new(x1t, ya), x1t - la, ra - x1t));
            mesh.colored_vertex(Pos2::new(x1b, yb), shade(Pos2::new(x1b, yb), x1b - lb, rb - x1b));
            mesh.colored_vertex(Pos2::new(x0b, yb), shade(Pos2::new(x0b, yb), x0b - lb, rb - x0b));
            mesh.add_triangle(id, id + 1, id + 2);
            mesh.add_triangle(id, id + 2, id + 3);
        }
    }
    mesh
}

/// 相邻行之间补到最大 `ROW_STEP` 的间距，柔光在竖向上才不会一段一段的。
fn dense_rows(rows: Vec<(f32, f32, f32)>) -> Vec<(f32, f32, f32)> {
    let mut out = Vec::with_capacity(rows.len() * 2);
    for w in rows.windows(2) {
        let (ya, la, ra) = w[0];
        let (yb, lb, rb) = w[1];
        out.push(w[0]);
        let n = ((yb - ya) / ROW_STEP).ceil() as usize;
        for i in 1..n {
            let t = i as f32 / n as f32;
            out.push((ya + (yb - ya) * t, la + (lb - la) * t, ra + (rb - ra) * t));
        }
    }
    if let Some(last) = rows.last() {
        out.push(*last);
    }
    out
}

/// 一行的采样列：贴边固定偏移、中间等分，一共 `COLS` 个。
fn columns(l: f32, r: f32) -> [f32; COLS] {
    let width = (r - l).max(0.0);
    let mut xs = [0.0f32; COLS];
    if width >= NARROW_W {
        for (i, &o) in EDGE_OFF.iter().enumerate() {
            xs[i] = l + o;
        }
        let inner = width - EDGE_OFF[EDGE_OFF.len() - 1] * 2.0;
        for i in 0..MID_COLS {
            xs[EDGE_OFF.len() + i] = l + EDGE_OFF[EDGE_OFF.len() - 1] + inner * (i + 1) as f32 / (MID_COLS + 1) as f32;
        }
        for (i, &o) in EDGE_OFF.iter().rev().enumerate() {
            xs[EDGE_OFF.len() + MID_COLS + i] = r - o;
        }
    } else {
        for (i, x) in xs.iter_mut().enumerate() {
            *x = l + width * i as f32 / (COLS - 1) as f32;
        }
    }
    xs
}

fn gauss(x: f32, center: f32, sigma: f32) -> f32 {
    let t = (x - center) / sigma.max(1e-3);
    (-t * t).exp()
}

/// 预乘空间里的 source-over 叠加。
fn over(c: &mut [f32; 3], a: &mut f32, src: [f32; 3], sa: f32) {
    let sa = sa.clamp(0.0, 1.0);
    if sa <= 0.0005 {
        return;
    }
    for i in 0..3 {
        c[i] = c[i] * (1.0 - sa) + src[i] * sa;
    }
    *a += sa * (1.0 - *a);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body() -> Rect {
        Rect::from_min_size(Pos2::ZERO, eframe::egui::vec2(419.0, 140.0))
    }

    /// 网格里 alpha 最大的顶点（用于判断亮边在哪）。
    fn peak(mesh: &Mesh) -> (Pos2, u8) {
        mesh.vertices.iter().map(|v| (v.pos, v.color.a())).fold((Pos2::ZERO, 0), |a, b| if b.1 > a.1 { b } else { a })
    }

    fn sample(mesh: &Mesh, x: f32, y: f32) -> u8 {
        mesh.vertices
            .iter()
            .min_by(|a, b| (a.pos.distance(Pos2::new(x, y))).total_cmp(&b.pos.distance(Pos2::new(x, y))))
            .map(|v| v.color.a())
            .unwrap()
    }

    fn pill_rows() -> Vec<(f32, f32, f32)> {
        crate::shape::capsule_sections(Rect::from_min_size(Pos2::new(0.0, 0.0), eframe::egui::vec2(36.0, 120.0)), 18.0)
    }

    #[test]
    fn light_is_brightest_on_the_rim_and_fades_inward() {
        let l = Liquid::new();
        let b = body();
        let rim = l.shade(Pos2::new(0.4, 70.0), 0.4, 418.6, b, false, false, false).a();
        let inner = l.shade(Pos2::new(8.0, 70.0), 8.0, 411.0, b, false, false, false).a();
        let middle = l.shade(Pos2::new(210.0, 60.0), 210.0, 209.0, b, false, false, false).a();
        assert!(rim > 8, "外沿要有可见的折射柔光（更亮的一圈细线由描边补上）：{rim}");
        assert!(rim > inner && inner > middle - 2, "亮边向内衰减，岛心几乎透明：{rim}/{inner}/{middle}");
        assert!(middle <= 24, "岛心不能盖住文字：{middle}");
    }

    #[test]
    fn light_glass_has_a_brighter_edge_than_dark_glass() {
        let l = Liquid::new();
        let b = body();
        let dark = l.shade(Pos2::new(0.4, 70.0), 0.4, 418.6, b, false, false, false).a();
        let light = l.shade(Pos2::new(0.4, 70.0), 0.4, 418.6, b, false, true, false).a();
        assert!(light > dark, "浅色玻璃的边光更亮才压得住白底：{light} vs {dark}");
    }

    #[test]
    fn bead_follows_the_cursor_and_fades_when_it_leaves() {
        let mut l = Liquid::new();
        let b = body();
        let (spot, away) = (Pos2::new(120.0, 2.0), Pos2::new(320.0, 2.0));
        l.advance(0.1, 0.0, Some(0.3), false);
        for _ in 0..30 {
            l.advance(0.016, 0.0, Some(0.3), false);
        }
        let lit = l.shade(spot, 1.0, 298.0, b, false, false, false).a();
        let dim = l.shade(away, 1.0, 98.0, b, false, false, false).a();
        assert!(lit > dim + 15, "光斑要落在光标处：{lit} vs {dim}");
        // 光标离开后光斑淡出，最终停止刷新。
        for _ in 0..120 {
            l.advance(0.016, 0.0, None, false);
        }
        assert_eq!(l.anchor_a, 0.0, "光斑必须收干净");
        assert!(!l.animating(), "静止后不应继续刷新");
        let after = l.shade(spot, 1.0, 298.0, b, false, false, false).a();
        assert!(after < lit, "光斑离开后应当变暗：{after} vs {lit}");
    }

    #[test]
    fn expanding_kicks_the_edge_then_settles() {
        let mut l = Liquid::new();
        let b = body();
        let idle = l.shade(Pos2::new(0.6, 70.0), 0.6, 418.4, b, false, false, false).a();
        l.advance(0.016, 0.0, Some(0.5), false);
        l.advance(0.016, 0.6, Some(0.5), false);
        assert!(l.swell > 0.05, "展开要带起回弹：{}", l.swell);
        assert!(l.animating(), "回弹期间要刷新");
        let kicked = l.shade(Pos2::new(0.6, 70.0), 0.6, 418.4, b, false, false, false).a();
        assert!(kicked > idle, "回弹时边沿更亮：{kicked} vs {idle}");
        for _ in 0..120 {
            l.advance(0.016, 0.6, Some(0.5), false);
        }
        assert_eq!(l.swell, 0.0, "回弹必须衰减干净");
        assert!(!l.animating(), "回弹结束后不应继续刷新");
    }

    #[test]
    fn shimmer_only_runs_while_playing_and_moves_the_light() {
        let mut l = Liquid::new();
        l.advance(0.016, 0.0, Some(0.5), false);
        assert!(!l.animating() || l.anchor_a < 0.99);
        // 光斑淡出约需一秒；之后必须回到「完全静止」。
        for _ in 0..140 {
            l.advance(0.016, 0.0, None, false);
        }
        assert!(!l.animating(), "没播放、没光标时保持静止");
        l.advance(0.016, 0.0, None, true);
        assert!(l.animating(), "播放时有流光");
        let phase = l.phase;
        for _ in 0..30 {
            l.advance(0.016, 0.0, None, true);
        }
        assert_ne!(l.phase, phase, "流光相位要往前走");
    }

    #[test]
    fn mesh_is_edge_dense_and_covers_the_shape() {
        let mut l = Liquid::new();
        l.advance(0.016, 0.0, Some(0.5), false);
        let rows = crate::shape::sections(body(), 17.6, 16.0, 33.0);
        let b = body();
        let m = mesh(rows, &|at, left, right| l.shade(at, left, right, b, false, false, false));
        assert!(!m.vertices.is_empty());
        assert!(m.indices.len() % 3 == 0);
        // 顶点都落在岛体范围内（含刘海肩部向外翻的 17.6 点）。
        for v in &m.vertices {
            assert!(v.pos.x >= -17.7 && v.pos.x <= 436.7 && v.pos.y >= -0.01 && v.pos.y <= 140.01, "{:?}", v.pos);
        }
        // 最亮的顶点在轮廓附近，而不是岛心。
        let (at, a) = peak(&m);
        let edge = at.x.min(419.0 - at.x).min(140.0 - at.y).min(at.y);
        assert!(a > 20, "轮廓附近要有可见亮边：{a} @ {at:?}");
        assert!(edge < 4.0 || a < 80, "最亮的点不能跑到岛心：{at:?} {a}");
    }

    #[test]
    fn capsule_columns_stay_monotonic_and_inside() {
        for (l, r) in [(0.0, 419.0), (0.0, 36.0), (10.0, 25.0), (5.0, 5.0)] {
            let xs = columns(l, r);
            assert!(xs.iter().all(|x| *x >= l - 0.001 && *x <= r + 0.001), "{l}..{r}: {xs:?}");
            assert!(xs.windows(2).all(|w| w[1] >= w[0]), "{l}..{r} 必须单调：{xs:?}");
        }
    }

    #[test]
    fn pill_mesh_reaches_both_caps() {
        let l = Liquid::new();
        let rect = Rect::from_min_size(Pos2::new(0.0, 0.0), eframe::egui::vec2(36.0, 120.0));
        let m = mesh(pill_rows(), &|at, left, right| l.shade(at, left, right, rect, true, false, true));
        assert!(m.vertices.iter().any(|v| v.pos.y < 2.0), "胶囊顶部也要有边光");
        assert!(m.vertices.iter().any(|v| v.pos.y > 118.0), "胶囊底部也要有边光");
        // 顶部与底部对称：内容大致镜像。
        let top = sample(&m, 18.0, 1.0);
        let bottom = sample(&m, 18.0, 119.0);
        assert!((top as i32 - bottom as i32).abs() <= 40, "上下边光应当对称：{top} vs {bottom}");
    }
}
