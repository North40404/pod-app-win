//! 字形三角网抗锯齿（清晰度 D-77）：沿字形轮廓做 1 圈 alpha 渐变羽化边。
//!
//! **为什么需要**：egui 0.38 的 `Tessellator::tessellate_mesh` 对 `Shape::Mesh`
//! 原样 append（没有 feathering / AA），而 latex-rust 的 egui 后端把字形轮廓三角化
//! 成 mesh 发射。正文 14–16 px 时 STIX 的 stem 只有约 1.0–1.3 px，落不到整像素就会
//! 「1 px / 2 px / 断笔」随机出现——用户截图里的「字母、数字、角标粗细不一」正是
//! 这个（基线 PNG 只有 2 种颜色，可复现）。
//!
//! **做法**（不引入纹理/渲染目标，DPR 无关、缓存可共享）：
//! 1. 按坐标焊接后取三角网的**边界边**（earcut 的孔桥、scanline 的 slab 接缝都是
//!    内部边；只按 index 判会把接缝当边界画出黑线），组成闭环；
//! 2. 每个边界顶点沿 miter 方向**内缩 `w/2`** 得到不透明内圈、**外扩 `w/2`** 得到
//!    全透明外圈（拐角 miter 长度上限 2.5×）；
//! 3. 原三角网的边界顶点重定向到内缩点（实心区域收进半个羽化宽），内圈与外圈之间
//!    补两圈三角形，alpha 从 1 线性插值到 0。
//!
//! 这样羽化带**跨在真实轮廓两侧**：不会像「只在轮廓外扩」那样把字重整体加粗
//! （实测墨量 +45~60%），而是接近理想抗锯齿的覆盖率（墨量 0.90–1.05×）。
//!
//! **确定性**：边/环遍历全部基于排序后的 `Vec`，不用 HashMap 迭代（HashMap 的随机
//! 种子会让自接触顶点的环路走向在两次布局间不同 → 羽化点漂移）。同一输入两次布局
//! 的顶点坐标必须逐位一致（缓存/回放、跨帧稳定的前提）。
//!
//! 只影响字形 mesh；分数线/根号是 `Shape::Rect`、相框线是 `Shape::LineSegment`，
//! egui 本身已对它们做 AA，不在这里处理。
//!
//! 成本：每个 glyph 只多约「边界顶点数」个顶点与 2×边界边数个三角形；冷布局一次
//! O(n log n) 排序线性扫描，回放不变（进缓存）。

use std::sync::Arc;

use egui::epaint::Vertex;
use egui::{Color32, Mesh, Pos2, Shape, Vec2};

/// 焊接坐标的量化粒度（1/64 px）：只合并几何上同一点，不影响轮廓形状。
const WELD_SCALE: f32 = 64.0;

/// 拐角 miter 长度上限（相对半羽化宽），避免尖角长刺。
const MITER_LIMIT: f32 = 2.5;

/// 返回带羽化边的 mesh；没有边界（理论上不会）时返回 `None`。
pub(crate) fn fringed_mesh(mesh: &Mesh, width_px: f32) -> Option<Mesh> {
    if width_px <= 0.0 || !width_px.is_finite() || mesh.indices.len() < 3 {
        return None;
    }
    let positions: Vec<Pos2> = mesh.vertices.iter().map(|vertex| vertex.pos).collect();
    let (weld_of, weld_pos, representative) = weld(&positions);

    // 三角形 → 有向边（带三角形方向），按 (from, to) 排序。
    let mut edges: Vec<(u32, u32, f32)> = Vec::with_capacity(mesh.indices.len());
    let (triangles, _remainder) = mesh.indices.as_chunks::<3>();
    for triangle in triangles {
        let (Some(&ia), Some(&ib), Some(&ic)) = (
            weld_of.get(triangle[0] as usize),
            weld_of.get(triangle[1] as usize),
            weld_of.get(triangle[2] as usize),
        ) else {
            return None;
        };
        if ia == ib || ib == ic || ia == ic {
            continue;
        }
        let cross = cross(
            weld_pos[ia as usize],
            weld_pos[ib as usize],
            weld_pos[ic as usize],
        );
        if cross == 0.0 {
            continue;
        }
        let sign = if cross > 0.0 { 1.0 } else { -1.0 };
        edges.push((ia, ib, sign));
        edges.push((ib, ic, sign));
        edges.push((ic, ia, sign));
    }
    edges.sort_unstable_by_key(|&(a, b, _)| (a, b));

    // 边界 = 只出现一次、且反向边不存在的有向边（结果已按 (from, to) 排序）。
    let mut boundary: Vec<(u32, u32, f32)> = Vec::new();
    let mut index = 0;
    while index < edges.len() {
        let (a, b, sign) = edges[index];
        let mut next = index + 1;
        while next < edges.len() && edges[next].0 == a && edges[next].1 == b {
            next += 1;
        }
        if next - index == 1 {
            let reverse = edges.binary_search_by(|edge| (edge.0, edge.1).cmp(&(b, a)));
            if reverse.is_err() {
                boundary.push((a, b, sign));
            }
        }
        index = next;
    }
    if boundary.is_empty() {
        return None;
    }

    // 环遍历（边界已按 (from, to) 排序、未用边优先）→ 内缩点/外扩点。
    let half = width_px * 0.5;
    let mut inset_pos: Vec<Option<Pos2>> = vec![None; weld_pos.len()];
    let mut outer_index: Vec<Option<u32>> = vec![None; weld_pos.len()];
    let mut extra_vertices: Vec<Vertex> = Vec::new();
    let mut extra_indices: Vec<u32> = Vec::new();
    let mut used = vec![false; boundary.len()];
    let mut loop_ids: Vec<u32> = Vec::new();
    let mut loop_signs: Vec<f32> = Vec::new();
    let mut range_start = 0;
    while range_start < boundary.len() {
        let start = boundary[range_start].0;
        let range_end = boundary.partition_point(|edge| edge.0 <= start);
        for first in range_start..range_end {
            if used[first] {
                continue;
            }
            used[first] = true;
            loop_ids.clear();
            loop_signs.clear();
            loop_ids.push(start);
            let mut cursor = boundary[first].1;
            let mut cursor_sign = boundary[first].2;
            while cursor != start {
                loop_ids.push(cursor);
                loop_signs.push(cursor_sign);
                let from = boundary.partition_point(|edge| edge.0 < cursor);
                let to = boundary.partition_point(|edge| edge.0 <= cursor);
                let picked = (from..to).find(|&candidate| !used[candidate]);
                let Some(picked) = picked else {
                    break;
                };
                used[picked] = true;
                cursor = boundary[picked].1;
                cursor_sign = boundary[picked].2;
            }
            if cursor != start {
                continue;
            }
            loop_signs.push(cursor_sign); // 闭合边（最后顶点 → start）
            let count = loop_ids.len();
            if count < 3 || loop_signs.len() != count {
                continue;
            }
            for index in 0..count {
                let current = loop_ids[index];
                let previous = loop_ids[(index + count - 1) % count];
                let following = loop_ids[(index + 1) % count];
                let sign_prev = loop_signs[(index + count - 1) % count];
                let sign_next = loop_signs[index];
                let normal_prev = outward(&weld_pos, previous, current, sign_prev);
                let normal_next = outward(&weld_pos, current, following, sign_next);
                let (Some(normal_prev), Some(normal_next)) = (normal_prev, normal_next) else {
                    continue;
                };
                if inset_pos[current as usize].is_some() {
                    continue; // 自接触点：同一顶点只处理一次（两条环共用同一羽化点）
                }
                let mut miter = normal_prev + normal_next;
                if miter.length_sq() < 1.0e-9 {
                    miter = normal_next;
                }
                if miter.length_sq() < 1.0e-9 {
                    miter = normal_prev;
                }
                let length = miter.length();
                if !length.is_finite() || length <= 0.0 {
                    continue;
                }
                let miter = miter / length;
                // 拐角越尖 miter 越长：夹到 2.5×半羽化宽，避免长刺。
                let cos_half = miter.dot(normal_next).max(0.3);
                let offset = (half / cos_half).min(half * MITER_LIMIT);
                let position = weld_pos[current as usize];
                inset_pos[current as usize] = Some(position - miter * offset);
                let outer = u32::try_from(mesh.vertices.len() + extra_vertices.len()).ok()?;
                extra_vertices.push(Vertex {
                    pos: position + miter * offset,
                    uv: Pos2::ZERO,
                    color: Color32::TRANSPARENT,
                });
                outer_index[current as usize] = Some(outer);
            }
            // 羽化带：内圈（不透明）→ 外圈（透明），每条边界边两个三角形。
            for index in 0..count {
                let a = loop_ids[index];
                let b = loop_ids[(index + 1) % count];
                let (Some(ao), Some(bo)) = (outer_index[a as usize], outer_index[b as usize])
                else {
                    continue;
                };
                extra_indices.extend([representative[a as usize], representative[b as usize], bo]);
                extra_indices.extend([representative[a as usize], bo, ao]);
            }
        }
        range_start = range_end;
    }
    if extra_indices.is_empty() {
        return None;
    }

    // 原顶点表：边界代表点内缩到羽化内圈（颜色不变）；外圈顶点追加在末尾。
    let mut vertices = mesh.vertices.clone();
    for (welded, position) in inset_pos.iter().enumerate() {
        if let Some(position) = position {
            let target = representative.get(welded).copied().unwrap_or(0) as usize;
            if let Some(vertex) = vertices.get_mut(target) {
                vertex.pos = *position;
            }
        }
    }
    vertices.extend(extra_vertices);

    // 原三角网：边界顶点重定向到内缩后的代表点；再追加羽化带三角形。
    let mut indices = Vec::with_capacity(mesh.indices.len() + extra_indices.len());
    for index in &mesh.indices {
        let remapped = weld_of
            .get(*index as usize)
            .filter(|welded| inset_pos[**welded as usize].is_some())
            .map(|welded| representative[*welded as usize]);
        indices.push(remapped.unwrap_or(*index));
    }
    indices.extend(extra_indices);
    Some(Mesh {
        indices,
        vertices,
        texture_id: mesh.texture_id,
    })
}

/// 把全部 `Shape::Mesh` 原地替换成带羽化边的 mesh（其它 shape 不动）。
pub(crate) fn antialias_shapes(shapes: &mut [Shape], width_px: f32) {
    if width_px <= 0.0 || !width_px.is_finite() {
        return;
    }
    for shape in shapes.iter_mut() {
        if let Shape::Mesh(mesh) = shape
            && let Some(merged) = fringed_mesh(mesh, width_px)
        {
            *shape = Shape::Mesh(Arc::new(merged));
        }
    }
}

/// 按量化坐标焊接顶点：返回（原索引 → 焊接索引，焊接索引 → 坐标，焊接索引 → 代表原索引）。
///
/// 用排序而不是 HashMap，保证顺序确定、且小数组下更快。
fn weld(positions: &[Pos2]) -> (Vec<u32>, Vec<Pos2>, Vec<u32>) {
    let mut order: Vec<(i64, i64, u32)> = positions
        .iter()
        .enumerate()
        .map(|(index, position)| {
            (
                (position.x * WELD_SCALE).round() as i64,
                (position.y * WELD_SCALE).round() as i64,
                u32::try_from(index).unwrap_or(u32::MAX),
            )
        })
        .collect();
    order.sort_unstable();
    let mut weld_of = vec![0u32; positions.len()];
    let mut weld_pos: Vec<Pos2> = Vec::new();
    let mut representative: Vec<u32> = Vec::new();
    let mut previous: Option<(i64, i64)> = None;
    for &(x, y, original) in &order {
        let welded = if previous == Some((x, y)) {
            weld_pos.len().saturating_sub(1) as u32
        } else {
            let id = u32::try_from(weld_pos.len()).unwrap_or(u32::MAX);
            weld_pos.push(positions[original as usize]);
            representative.push(original);
            previous = Some((x, y));
            id
        };
        weld_of[original as usize] = welded;
    }
    (weld_of, weld_pos, representative)
}

fn cross(a: Pos2, b: Pos2, c: Pos2) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

/// 边界边 `from → to` 的外法线（按三角形方向 `sign`）。
fn outward(positions: &[Pos2], from: u32, to: u32, sign: f32) -> Option<Vec2> {
    let a = positions.get(from as usize)?;
    let b = positions.get(to as usize)?;
    let d = *b - *a;
    let normal = Vec2::new(d.y, -d.x) * sign;
    let length = normal.length();
    (length > 1.0e-9).then(|| normal / length)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vertex(x: f32, y: f32) -> Vertex {
        Vertex {
            pos: Pos2::new(x, y),
            uv: Pos2::ZERO,
            color: Color32::WHITE,
        }
    }

    fn square() -> Mesh {
        Mesh {
            indices: vec![0, 1, 2, 0, 2, 3],
            vertices: vec![
                vertex(0.0, 0.0),
                vertex(10.0, 0.0),
                vertex(10.0, 10.0),
                vertex(0.0, 10.0),
            ],
            texture_id: egui::TextureId::default(),
        }
    }

    #[test]
    fn fringe_keeps_opaque_interior_and_adds_transparent_outer_ring() {
        let mesh = square();
        let merged = fringed_mesh(&mesh, 0.5).expect("方框应有边界");
        // 4 个外圈顶点（每个边界顶点一个），每个边界边 2 个羽化三角形。
        assert_eq!(merged.vertices.len(), mesh.vertices.len() + 4);
        assert_eq!(merged.indices.len(), mesh.indices.len() + 4 * 2 * 3);
        for vertex in &merged.vertices[..mesh.vertices.len()] {
            assert_eq!(vertex.color, Color32::WHITE);
        }
        for vertex in &merged.vertices[mesh.vertices.len()..] {
            assert_eq!(vertex.color, Color32::TRANSPARENT);
        }
    }

    #[test]
    fn interior_is_inset_so_ink_weight_stays_honest() {
        let mesh = square();
        let merged = fringed_mesh(&mesh, 1.0).expect("方框应有边界");
        // 半羽化宽 0.5：代表点内缩（拐角 miter 后 ~0.707），外圈点外扩到 ~10.7。
        for vertex in &merged.vertices[..4] {
            let p = vertex.pos;
            assert!(
                p.x > 0.3 && p.x < 9.7 && p.y > 0.3 && p.y < 9.7,
                "内圈点应离开原始边界: {p:?}"
            );
        }
        for vertex in &merged.vertices[4..] {
            let p = vertex.pos;
            assert!(
                p.x < -0.3 || p.x > 10.3 || p.y < -0.3 || p.y > 10.3,
                "外圈点应离开原始边界: {p:?}"
            );
        }
    }

    #[test]
    fn degenerate_and_disabled_inputs_are_skipped() {
        let mesh = square();
        assert!(fringed_mesh(&mesh, 0.0).is_none());
        assert!(fringed_mesh(&mesh, f32::NAN).is_none());
        let empty = Mesh {
            indices: Vec::new(),
            vertices: Vec::new(),
            texture_id: egui::TextureId::default(),
        };
        assert!(fringed_mesh(&empty, 0.5).is_none());
    }

    #[test]
    fn interior_edges_are_not_fringed() {
        // 两个三角形共享一条内部边：内部边两个方向都出现，必须被判定为非边界。
        let mesh = Mesh {
            indices: vec![0, 1, 2, 2, 1, 3],
            vertices: vec![
                vertex(0.0, 0.0),
                vertex(10.0, 0.0),
                vertex(0.0, 10.0),
                vertex(10.0, 10.0),
            ],
            texture_id: egui::TextureId::default(),
        };
        let merged = fringed_mesh(&mesh, 0.5).expect("有边界");
        // 共享边 1-2 不产生羽化；边界顶点只有 4 个（焊接后）。
        assert_eq!(merged.vertices.len(), mesh.vertices.len() + 4);
    }

    #[test]
    fn duplicate_positions_are_welded() {
        // 坐标相同但 index 不同的顶点（earcut 孔桥 / scanline slab 接缝）不应被当成边界。
        let mesh = Mesh {
            indices: vec![0, 1, 2, 3, 4, 5],
            vertices: vec![
                vertex(0.0, 0.0),
                vertex(10.0, 0.0),
                vertex(5.0, 10.0),
                vertex(0.0, 0.0),
                vertex(10.0, 0.0),
                vertex(5.0, 10.0),
            ],
            texture_id: egui::TextureId::default(),
        };
        // 两个三角形完全重合：焊接后每条边两个方向都出现 → 无边界 → 不羽化。
        assert!(fringed_mesh(&mesh, 0.5).is_none());
    }

    #[test]
    fn geometry_is_deterministic_across_layout_instances() {
        let mesh = square();
        let first = fringed_mesh(&mesh, 0.5).expect("first");
        for _ in 0..8 {
            let again = fringed_mesh(&mesh, 0.5).expect("again");
            assert_eq!(first.indices, again.indices);
            for (a, b) in first.vertices.iter().zip(&again.vertices) {
                assert_eq!(a.pos, b.pos);
                assert_eq!(a.color, b.color);
            }
        }
    }
}
