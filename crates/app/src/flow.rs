//! 合并流图（egui 自绘）— 对应 Python `gui/merge_flow.py`。
//!
//! 交互：
//!   - 常驻右列目标节点（两行：文件名 + 末级目录名）；
//!   - 左键单击目标节点 → 左列展开其源视频链路（互斥）；再点或点空白收起；
//!   - 节点左侧三角 ▸/▼ 指示展开；"时长异常"目标显示红色感叹号徽标；
//!   - 悬停浮窗（明细）；右键：源节点[移除选中/打开所在文件夹]、目标[打开所在文件夹]；
//!   - 连线：待合并=红虚线 / 合并中=红虚线流动 / 已合并=绿实线 / 跳过=灰虚线 / 失败=红实线。

use crate::queue::{fmt_size, TargetItem, VideoItem};
use crate::theme::{Palette, ERR, OK, RUN, WARN};
use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Shape, Stroke, StrokeKind,
    Vec2,
};
use flashcomp_core::{fmt_duration, fmt_saving_pct, is_larger};
use std::path::PathBuf;
use std::time::Duration;

const NODE_H: f32 = 36.0;
const TGT_H: f32 = 44.0;
const SRC_W: f32 = 190.0;
const TGT_W: f32 = 200.0;
const PAD_X: f32 = 22.0;
const PAD_Y: f32 = 22.0;
const GAP_Y: f32 = 12.0;
const FLOW_STEP: f32 = 1.6;
/// 红虚线的单段长度 / 间隔（egui 流动偏移以二者之和为周期）
const DASH_LEN: f32 = 4.0;
const GAP_LEN: f32 = 3.5;
const DASH_PERIOD: f32 = DASH_LEN + GAP_LEN;

fn gray() -> Color32 {
    Color32::from_rgb(0x8a, 0x8b, 0x90)
}
fn muted() -> Color32 {
    Color32::from_rgb(0x9a, 0x9b, 0x9f)
}

fn grayish(status: &str) -> bool {
    matches!(
        status,
        "待探测" | "已探测" | "组数超限" | "单组超限" | "已合并产物"
    )
}

fn color_of(status: &str) -> Color32 {
    if grayish(status) {
        return gray();
    }
    match status {
        "待合并" => ERR,
        "合并中" => RUN,
        "已合并" => OK,
        "跳过" => WARN,
        "失败" => ERR,
        "时长异常" => ERR,
        _ => ERR,
    }
}

/// 流图视图状态（由 App 持有）。
#[derive(Default)]
pub struct FlowState {
    /// 当前展开的目标：(目录, 文件名)
    pub expanded_key: Option<(PathBuf, String)>,
    pub phase: f32,
}

impl FlowState {
    pub fn collapse(&mut self) {
        self.expanded_key = None;
    }
}

/// 流图交互回传给主窗口的动作。
#[derive(Debug, Clone)]
pub enum FlowAction {
    RemoveSource(usize),
    OpenFolder(PathBuf),
}

fn spread(n: usize, height: f32, node_h: f32) -> Vec<f32> {
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![height / 2.0];
    }
    let top = PAD_Y + node_h / 2.0;
    let bottom = height - PAD_Y - node_h / 2.0;
    let step = (bottom - top) / (n as f32 - 1.0);
    (0..n).map(|i| top + i as f32 * step).collect()
}

fn src_ys(n: usize, center_y: f32, height: f32) -> Vec<f32> {
    if n == 0 {
        return Vec::new();
    }
    let block = n as f32 * NODE_H + (n as f32 - 1.0) * GAP_Y;
    let mut top = center_y - block / 2.0;
    let min_top = PAD_Y;
    let max_top = (height - PAD_Y - block).max(min_top);
    top = top.clamp(min_top, max_top);
    (0..n)
        .map(|i| top + NODE_H / 2.0 + i as f32 * (NODE_H + GAP_Y))
        .collect()
}

fn bezier_points(p0: Pos2, p1: Pos2, p2: Pos2, p3: Pos2, steps: usize) -> Vec<Pos2> {
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let mt = 1.0 - t;
        let a = mt * mt * mt;
        let b = 3.0 * mt * mt * t;
        let c = 3.0 * mt * t * t;
        let d = t * t * t;
        pts.push(Pos2::new(
            a * p0.x + b * p1.x + c * p2.x + d * p3.x,
            a * p0.y + b * p1.y + c * p2.y + d * p3.y,
        ));
    }
    pts
}

fn line_shapes(pts: &[Pos2], status: &str, phase: f32) -> Vec<Shape> {
    if status == "已合并" || status == "时长异常" {
        return vec![Shape::line(pts.to_vec(), Stroke::new(2.2, OK))];
    }
    if status == "失败" {
        return vec![Shape::line(pts.to_vec(), Stroke::new(1.8, ERR))];
    }
    if grayish(status) || status == "跳过" {
        return Shape::dashed_line(pts, Stroke::new(1.4, gray()), 4.0, 3.5);
    }
    // 待合并 / 合并中：红虚线；合并中按相位流动
    // ⚠ dash_offset 必须归一到 [0, DASH_PERIOD)，不能传负数：egui 的
    // dashes_from_line 对负 offset 会把首段 dash 的起点算到路径起点**之前**
    // （start + vector * (负数/段长)），相位越负越多，线就从源节点框内部
    // 穿出来一直延伸到框左侧。
    if status == "合并中" {
        Shape::dashed_line_with_offset(
            pts,
            Stroke::new(1.8, ERR),
            &[DASH_LEN],
            &[GAP_LEN],
            phase.rem_euclid(DASH_PERIOD),
        )
    } else {
        Shape::dashed_line(pts, Stroke::new(1.8, ERR), DASH_LEN, GAP_LEN)
    }
}

fn elide(painter: &egui::Painter, text: &str, font: &FontId, max_w: f32) -> String {
    if painter
        .layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
        .size()
        .x
        <= max_w
    {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let s: String = chars.iter().collect::<String>() + "…";
        if painter
            .layout_no_wrap(s.clone(), font.clone(), Color32::WHITE)
            .size()
            .x
            <= max_w
        {
            return s;
        }
    }
    "…".into()
}

fn find_link<'a>(
    links: &'a [(Vec<usize>, usize)],
    key: &(PathBuf, String),
    tgt: &[TargetItem],
) -> Option<(&'a Vec<usize>, usize)> {
    for (rows, tgt_row) in links {
        if let Some(t) = tgt.get(*tgt_row) {
            if t.directory == key.0 && t.name == key.1 {
                return Some((rows, *tgt_row));
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn draw_node(painter: &egui::Painter, r: Rect, name: &str, status: &str, p: Palette, dark: bool) {
    let color = color_of(status);
    let fill = if dark {
        Color32::from_rgba_unmultiplied(255, 255, 255, 12)
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, 8)
    };
    painter.rect(
        r,
        CornerRadius::same(8),
        fill,
        Stroke::new(1.6, color),
        StrokeKind::Inside,
    );
    let font = FontId::proportional(12.0);
    let avail = r.width() - 24.0;
    let text = elide(painter, name, &font, avail);
    painter.text(
        Pos2::new(r.left() + 12.0, r.center().y),
        Align2::LEFT_CENTER,
        text,
        font,
        p.text,
    );
}

fn draw_target(
    painter: &egui::Painter,
    r: Rect,
    item: &TargetItem,
    expanded: bool,
    p: Palette,
    dark: bool,
) {
    let color = color_of(&item.status);
    let fill = if dark {
        Color32::from_rgba_unmultiplied(255, 255, 255, 12)
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, 8)
    };
    painter.rect(
        r,
        CornerRadius::same(8),
        fill,
        Stroke::new(1.6, color),
        StrokeKind::Inside,
    );
    let lx = r.left() + 11.0;
    let cy = r.center().y;
    if item.status == "时长异常" {
        painter.circle_filled(Pos2::new(lx, cy), 7.2, ERR);
        painter.text(
            Pos2::new(lx, cy),
            Align2::CENTER_CENTER,
            "!",
            FontId::proportional(13.0),
            Color32::WHITE,
        );
    } else {
        let pts: Vec<Pos2> = if expanded {
            vec![
                Pos2::new(lx - 3.4, cy - 1.6),
                Pos2::new(lx + 3.4, cy - 1.6),
                Pos2::new(lx, cy + 2.6),
            ]
        } else {
            vec![
                Pos2::new(lx - 1.6, cy - 3.4),
                Pos2::new(lx - 1.6, cy + 3.4),
                Pos2::new(lx + 2.6, cy),
            ]
        };
        painter.add(Shape::convex_polygon(pts, gray(), Stroke::NONE));
    }
    let text_left = r.left() + 24.0;
    let avail = r.right() - 10.0 - text_left;
    if avail <= 10.0 {
        return;
    }
    let font = FontId::proportional(12.0);
    let name = elide(painter, &item.name, &font, avail);
    painter.text(
        Pos2::new(r.right() - 10.0, r.top() + 13.0),
        Align2::RIGHT_CENTER,
        name,
        font,
        p.text,
    );
    let dirname = item
        .directory
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| item.directory.display().to_string());
    let font2 = FontId::proportional(10.5);
    let dir2 = elide(painter, &dirname, &font2, avail);
    painter.text(
        Pos2::new(r.right() - 10.0, r.top() + 30.0),
        Align2::RIGHT_CENTER,
        dir2,
        font2,
        muted(),
    );
}

fn target_tooltip(ui: &mut egui::Ui, p: Palette, t: &TargetItem) {
    ui.label(
        egui::RichText::new(format!(
            "{} · {}",
            t.name,
            t.directory
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        ))
        .strong(),
    );
    ui.label(format!(
        "视频数: {} · 原始合计: {}",
        t.video_count,
        fmt_size(t.orig_total)
    ));
    let (label, saving) = if t.output_size > 0 && t.orig_total > 0 {
        let txt = fmt_saving_pct(t.output_size, t.orig_total);
        if is_larger(t.output_size, t.orig_total) {
            ("体积变化", txt)
        } else {
            ("节省率", txt)
        }
    } else {
        ("节省率", "—".to_string())
    };
    ui.label(format!(
        "目标大小: {} · {}: {}",
        if t.output_size > 0 {
            fmt_size(t.output_size)
        } else {
            "—".into()
        },
        label,
        saving
    ));
    if t.duration_actual > 0.0 {
        ui.label(format!(
            "时长: {} (源合计 {})",
            fmt_duration(t.duration_actual),
            fmt_duration(t.duration_expected)
        ));
    }
    ui.label(format!("状态: {}", t.status));
    if t.status == "时长异常" {
        ui.colored_label(
            ERR,
            "⚠ 成片时长与源视频总时长偏差过大, 可能存在卡帧/黑屏段, 请检查!",
        );
    }
    ui.label(
        egui::RichText::new(t.directory.join(&t.name).display().to_string())
            .color(p.muted)
            .size(11.0),
    );
}

fn source_tooltip(ui: &mut egui::Ui, p: Palette, it: &VideoItem) {
    ui.label(egui::RichText::new(it.path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()).strong());
    ui.label(format!("格式: {} · 编码: {}", it.fmt_label(), it.codec_label()));
    ui.label(format!(
        "分辨率: {} · 大小: {}",
        it.resolution_label(),
        fmt_size(it.size)
    ));
    ui.label(format!(
        "目标: {} · 状态: {}",
        if it.target.is_empty() { "—" } else { &it.target },
        it.status
    ));
    ui.label(
        egui::RichText::new(it.path.display().to_string())
            .color(p.muted)
            .size(11.0),
    );
}

/// 绘制合并流图并处理交互；返回需要主窗口执行的动作。
pub fn ui_flow(
    ui: &mut egui::Ui,
    p: Palette,
    dark: bool,
    st: &mut FlowState,
    src: &[VideoItem],
    tgt: &[TargetItem],
    links: &[(Vec<usize>, usize)],
) -> Option<FlowAction> {
    let mut action: Option<FlowAction> = None;
    let n_t = tgt.len();

    // 清理失效的展开键
    let expanded: Option<(usize, Vec<usize>)> = st.expanded_key.as_ref().and_then(|key| {
        find_link(links, key, tgt).map(|(rows, tgt_row)| (tgt_row, rows.clone()))
    });
    if st.expanded_key.is_some() && expanded.is_none() {
        st.expanded_key = None;
    }

    let n_s = expanded.as_ref().map(|e| e.1.len()).unwrap_or(0);
    let need = (n_t as f32 * (TGT_H + GAP_Y)).max(n_s as f32 * (NODE_H + GAP_Y) + TGT_H);
    let canvas_h = (PAD_Y * 2.0 + need).max(150.0);
    let canvas_w = ui.available_width().max(340.0);

    let active = tgt.iter().any(|t| t.status == "合并中");
    if active {
        // egui 语义与 Qt 相反：dash_offset 为虚线图案在路径上的起点距离，
        // 递增 → 图案自源向目标流动；取模保证长期运行始终落在 [0, DASH_PERIOD)，
        // 不会滚成大负数（负 offset 会让首段虚线画到路径起点之前，穿过源节点框）。
        st.phase = (st.phase + FLOW_STEP).rem_euclid(DASH_PERIOD);
        ui.ctx().request_repaint_after(Duration::from_millis(33));
    }

    let (rect, bg_resp) = ui.allocate_exact_size(Vec2::new(canvas_w, canvas_h), Sense::click());
    let painter = ui.painter_at(rect);
    let origin = rect.min;
    let w = canvas_w;
    let h = canvas_h;

    if n_t == 0 {
        let c = rect.center();
        painter.text(
            c - Vec2::new(0.0, 10.0),
            Align2::CENTER_CENTER,
            "拖入包含视频的文件夹后，此处显示合并流图",
            FontId::proportional(12.5),
            gray(),
        );
        painter.text(
            c + Vec2::new(0.0, 10.0),
            Align2::CENTER_CENTER,
            "(单击目标视频节点可展开其来源链路)",
            FontId::proportional(12.5),
            gray(),
        );
        return None;
    }

    // 几何
    let yt = spread(n_t, h, TGT_H);
    let tgt_rects: Vec<Rect> = yt
        .iter()
        .map(|&y| {
            Rect::from_min_size(
                origin + Vec2::new(w - PAD_X - TGT_W, y - TGT_H / 2.0),
                Vec2::new(TGT_W, TGT_H),
            )
        })
        .collect();
    let mut src_rects: Vec<Rect> = Vec::new();
    let mut src_rows: Vec<usize> = Vec::new();
    if let Some((tgt_row, rows)) = &expanded {
        let center_y = *yt.get(*tgt_row).unwrap_or(&(h / 2.0));
        for y in src_ys(rows.len(), center_y, h) {
            src_rects.push(Rect::from_min_size(
                origin + Vec2::new(PAD_X, y - NODE_H / 2.0),
                Vec2::new(SRC_W, NODE_H),
            ));
        }
        src_rows = rows.clone();
    }

    // 连线（仅展开的目标；先画线，节点覆盖其上）
    if let Some((tgt_row, rows)) = &expanded {
        if let Some(t_item) = tgt.get(*tgt_row) {
            let r_t = tgt_rects[*tgt_row];
            let status = t_item.status.as_str();
            let x0 = origin.x + PAD_X + SRC_W;
            let x1 = r_t.left();
            let y1 = r_t.center().y;
            for (r_s, &sr) in src_rects.iter().zip(rows.iter()) {
                if sr >= src.len() {
                    continue;
                }
                let y0 = r_s.center().y;
                let mid = (x1 - x0) * 0.5;
                let pts = bezier_points(
                    Pos2::new(x0, y0),
                    Pos2::new(x0 + mid, y0),
                    Pos2::new(x1 - mid, y1),
                    Pos2::new(x1 - 5.0, y1),
                    26,
                );
                painter.extend(line_shapes(&pts, status, st.phase));
                let fill = if status == "跳过" {
                    gray()
                } else {
                    color_of(status)
                };
                painter.add(Shape::convex_polygon(
                    vec![
                        Pos2::new(x1 - 1.0, y1),
                        Pos2::new(x1 - 7.0, y1 - 3.4),
                        Pos2::new(x1 - 7.0, y1 + 3.4),
                    ],
                    fill,
                    Stroke::NONE,
                ));
                painter.circle_filled(Pos2::new(x0 + 1.5, y0), 2.6, fill);
            }
        }
    }

    // 收起时的左列提示
    if expanded.is_none() {
        let left = origin.x + PAD_X;
        let right = tgt_rects[0].left() - PAD_X;
        if right - left > 80.0 {
            let cx = (left + right) / 2.0;
            let cy = rect.center().y;
            painter.text(
                Pos2::new(cx, cy - 8.0),
                Align2::CENTER_CENTER,
                "单击目标视频节点",
                FontId::proportional(12.0),
                muted(),
            );
            painter.text(
                Pos2::new(cx, cy + 8.0),
                Align2::CENTER_CENTER,
                "展开其来源链路",
                FontId::proportional(12.0),
                muted(),
            );
        }
    }

    // 源节点（仅展开时）
    for (r_s, &sr) in src_rects.iter().zip(src_rows.iter()) {
        if sr < src.len() {
            let name = src[sr]
                .path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            draw_node(&painter, *r_s, &name, &src[sr].status, p, dark);
        }
    }

    // 目标节点（常驻）
    let expanded_tgt = expanded.as_ref().map(|e| e.0);
    for (i, r_t) in tgt_rects.iter().enumerate() {
        if let Some(t) = tgt.get(i) {
            draw_target(&painter, *r_t, t, expanded_tgt == Some(i), p, dark);
        }
    }

    // 点空白处收起
    if bg_resp.clicked() {
        st.collapse();
    }

    // 交互：目标节点
    for (i, r_t) in tgt_rects.iter().enumerate() {
        if i >= tgt.len() {
            continue;
        }
        let resp = ui
            .interact(*r_t, ui.scope_id().with(("flow_tgt", i)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.clicked() {
            let key = (tgt[i].directory.clone(), tgt[i].name.clone());
            if st.expanded_key.as_ref() == Some(&key) {
                st.expanded_key = None;
            } else {
                st.expanded_key = Some(key);
            }
        }
        resp.context_menu(|ui| {
            if ui.button("打开所在文件夹").clicked() {
                action = Some(FlowAction::OpenFolder(tgt[i].directory.clone()));
                ui.close();
            }
        });
        let _ = resp.on_hover_ui(|ui| target_tooltip(ui, p, &tgt[i]));
    }

    // 交互：源节点（展开时）
    for (r_s, &sr) in src_rects.iter().zip(src_rows.iter()) {
        if sr >= src.len() {
            continue;
        }
        let resp = ui
            .interact(*r_s, ui.scope_id().with(("flow_src", sr)), Sense::click())
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        resp.context_menu(|ui| {
            if ui.button("移除选中").clicked() {
                action = Some(FlowAction::RemoveSource(sr));
                ui.close();
            }
            if ui.button("打开所在文件夹").clicked() {
                if let Some(dir) = src[sr].path.parent() {
                    action = Some(FlowAction::OpenFolder(dir.to_path_buf()));
                }
                ui.close();
            }
        });
        let _ = resp.on_hover_ui(|ui| source_tooltip(ui, p, &src[sr]));
    }

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn animated_flow_never_draws_behind_path_start() {
        let pts = vec![
            Pos2::new(100.0, 50.0),
            Pos2::new(250.0, 50.0),
            Pos2::new(400.0, 120.0),
        ];
        // 负 offset（旧实现 phase 一直累减）会让首段虚线起点落在路径起点之前
        for phase in [-1.6f32, -100.0, -100_000.0] {
            for sh in line_shapes(&pts, "合并中", phase) {
                if let Shape::LineSegment { points: [a, b], .. } = sh {
                    assert!(
                        a.x >= 100.0 - 0.01 && b.x >= 100.0 - 0.01,
                        "phase {phase}: {a:?}->{b:?} 越过路径起点（源节点框）"
                    );
                }
            }
        }
        // rem_euclid 后相位始终非负
        for p in [0.0f32, 1.6, 7.4, -1.6, -12345.0] {
            let o = p.rem_euclid(DASH_PERIOD);
            assert!((0.0..DASH_PERIOD).contains(&o), "{p} -> {o}");
        }
    }
}
