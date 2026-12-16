//! Shapes merged into one: the backgrounds of a container's direct children,
//! drawn as a single smooth union — see
//! [`Container::merge_children`](crate::widgets::Container::merge_children).
//!
//! A container that merges says so on its render node. Flatten, where every
//! child's world transform is already being composed, collects each direct
//! child's background — the commands the child marked as its own box — and
//! emits one [`DrawCommand::MergedShape`] in their place, at the container's
//! own place in paint order. The renderer turns that into one instance whose
//! members are records in a storage buffer, and the fragment shader folds
//! their distances with a polynomial smooth minimum.
//!
//! Members that blur their backdrop alike have their blurs merged the same
//! way: one [`DrawCommand::BackdropBlur`] cut to the same smooth union, neck
//! included, ahead of the merged shape — so the fill lands on the frost, as a
//! lone container's does.

use std::rc::Rc;

use super::commands::{BlurShape, Border, CornerRadii, DrawCommand};
use super::flatten::union_of;
use super::tree::RenderNode;
use super::types::Shadows;
use crate::backdrop::BackdropBlur;
use crate::shape::PlacedShape;
use crate::transform::Transform;
use crate::widgets::{Color, Rect};
use smallvec::SmallVec;

/// The most members one merged shape takes. Children past it are drawn on
/// their own: a fragment walks every member, so the cost of a merged shape
/// grows with each one, and a bound keeps that cost something a layout can
/// see.
pub const MAX_MEMBERS: usize = 16;

/// What a container that merges its children declares on its render node.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MergeChildren {
    /// How close two members come before their outlines reach for each other,
    /// in logical pixels; a neck joins them once the gap is half of it. `0.0`
    /// is a plain union: overlapping members become one shape, and members
    /// apart stay apart.
    pub distance: f32,
    /// The container's own border, drawn along the merged outline in place
    /// of the members' borders.
    pub border: Option<Border>,
    /// The container's own outer shadows, cast by the merged shape. Its
    /// inset ones stay on its own box.
    pub shadows: Shadows,
}

/// One child's background, as a merged shape holds it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MergeMember {
    /// The box, in the member's own space.
    pub rect: Rect,
    pub radius: CornerRadii,
    pub curvature: f32,
    /// The fill. Transparent for a member that draws only a border.
    pub color: Color,
    pub border: Option<Border>,
    /// The member's own space to the merged command's.
    pub placement: Transform,
    /// The member's own opacity, under the one the command is drawn at.
    pub opacity: f32,
}

/// The outline a backdrop blur is cut to when it is the blur of a merging
/// container's members: their smooth union, as the merged shape draws it.
#[derive(Debug, Clone, PartialEq)]
pub struct MergedOutline {
    /// Each member's colour is white at the member's own opacity: a member
    /// fading out takes its share of the frost with it, blended along the
    /// neck as a fill is.
    pub members: Vec<MergeMember>,
    /// The merge distance, as [`MergeChildren::distance`].
    pub distance: f32,
}

impl MergedOutline {
    /// The boxes the compositor's region adds over the necks: one between each
    /// two members whose boxes come within half the distance of each other,
    /// which is where a neck joins them, spanning the gap and as wide as what
    /// the two have side by side. Members whose boxes already meet are left to
    /// their own shapes.
    ///
    /// In the merged command's own space. A box cannot follow the neck's
    /// curve, so it claims the corners of the gap the neck pinches away from.
    pub(crate) fn necks(&self) -> Vec<Rect> {
        let boxes: Vec<Rect> = self
            .members
            .iter()
            .map(|member| member.placement.map_rect(member.rect))
            .collect();
        let reach = self.distance.max(0.0) * 0.5;
        let mut necks = Vec::new();
        for (i, a) in boxes.iter().enumerate() {
            necks.extend(boxes[i + 1..].iter().filter_map(|b| between(*a, *b, reach)));
        }
        necks
    }
}

/// The box between `a` and `b` when they are apart and no further than
/// `reach`: on each axis, the gap where they are apart there and the span they
/// share where they are not.
fn between(a: Rect, b: Rect, reach: f32) -> Option<Rect> {
    let axis = |a0: f32, a1: f32, b0: f32, b1: f32| {
        let (low, high) = (a0.max(b0), a1.min(b1));
        (low.min(high), low.max(high), (low - high).max(0.0))
    };
    let (x0, x1, gap_x) = axis(a.x, a.x + a.width, b.x, b.x + b.width);
    let (y0, y1, gap_y) = axis(a.y, a.y + a.height, b.y, b.y + b.height);
    let gap = gap_x.hypot(gap_y);
    (gap > 0.0 && gap <= reach).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

/// What collecting a container's members produced: the merged command, the
/// blur cut to the same outline, the shadows the members cast on their own,
/// and which of each child's commands the merged shape stands in for.
pub(crate) struct Gathered {
    pub(crate) command: Rc<DrawCommand>,
    /// The members' backdrop blur, merged: drawn before the merged shape, as
    /// a lone container's blur is drawn before its fill. `None` unless every
    /// member blurs, and alike.
    pub(crate) blur: Option<Rc<DrawCommand>>,
    /// A member's own shadow, which is not the merged shape's: drawn beneath
    /// it as the member would have drawn it, as `(child, shadow command)`.
    pub(crate) shadows: Vec<(usize, Rc<DrawCommand>)>,
    /// Per child, the commands the merged shape replaces, by address — the
    /// same `Rc` the child's node holds, which a replay of the child's own
    /// cache hands back too.
    pub(crate) taken: Vec<Taken>,
    /// The child each member is the background of, in member order.
    members_of: Vec<usize>,
    merge: MergeChildren,
}

impl Gathered {
    /// The merged command and the merged blur once `children` are no longer
    /// members, each `None` when no member is left.
    pub(crate) fn without(
        &self,
        children: &[usize],
    ) -> (Option<Rc<DrawCommand>>, Option<Rc<DrawCommand>>) {
        let DrawCommand::MergedShape { members, .. } = &*self.command else {
            unreachable!("gather builds a merged shape")
        };
        let kept: Vec<MergeMember> = members
            .iter()
            .zip(&self.members_of)
            .filter(|(_, child)| !children.contains(child))
            .map(|(member, _)| *member)
            .collect();
        let blur = self.blur.as_deref().and_then(|blur| {
            let DrawCommand::BackdropBlur {
                radius, sources, ..
            } = blur
            else {
                unreachable!("gather builds a backdrop blur")
            };
            merged_blur(
                &kept,
                &self.merge,
                BackdropBlur::new(*radius).sources(*sources),
            )
        });
        (merged_shape(kept, &self.merge), blur)
    }
}

/// One child's fill, its border frame and its backdrop blur, at most.
pub(crate) type Taken = SmallVec<[*const DrawCommand; 3]>;

/// Why a child with a background was drawn on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeftOut {
    /// Its fill is a gradient, which the merged shape cannot blend.
    Gradient,
    /// [`MAX_MEMBERS`] came before it.
    TooMany,
    /// It was composited as a layer, which holds its background, blurred or
    /// faded with the rest of it.
    Layer,
    /// Its backdrop blur is not the first member's, and one outline is
    /// blurred at one radius.
    BlurRadius,
}

impl LeftOut {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Gradient => "its fill is a gradient, which a merged shape does not blend",
            Self::TooMany => "a merged shape takes no more members than `MAX_MEMBERS`",
            Self::Layer => "it is drawn as a layer, which holds its background",
            Self::BlurRadius => {
                "its backdrop blur differs from the first member's, and a merged \
                 shape blurs its whole outline at one radius"
            }
        }
    }
}

/// Collect the backgrounds of `node`'s direct children into one merged
/// command, or `None` when no child draws one.
///
/// A child's background is every `RoundedRect` it marked as one — its fill,
/// and the border frame a container draws as a second command. A child whose
/// fill is a gradient keeps its background, as does every child past
/// [`MAX_MEMBERS`], and one whose backdrop blur differs from the first
/// member's; `left_out` hears about each. A child that turns out to be drawn
/// as a layer is only known once it is flattened, and is left out then — see
/// [`Gathered::without`].
///
/// When every member blurs its backdrop alike, their blurs are taken too and
/// merged into one, cut to the merged outline. When only some do, each keeps
/// its own.
pub(crate) fn gather(
    node: &RenderNode,
    merge: &MergeChildren,
    mut left_out: impl FnMut(LeftOut),
) -> Option<Gathered> {
    let mut members = Vec::new();
    let mut members_of = Vec::new();
    let mut shadows = Vec::new();
    let mut taken = Vec::with_capacity(node.children.len());
    // Each member's own blur: its child, its command and what it asks for.
    let mut own_blurs = Vec::new();

    for (index, child) in node.children.iter().enumerate() {
        taken.push(Taken::new());
        let mut member: Option<MergeMember> = None;
        let mut riding = None;
        let mut own_shadows = Vec::new();
        let mut gradient = false;
        let mut replaced = Taken::new();
        let mut blur = None;
        for command in &child.commands {
            if let DrawCommand::BackdropBlur {
                sources,
                radius,
                shape: BlurShape::Rounded { .. },
                ..
            } = &**command
            {
                blur = Some((
                    BackdropBlur::new(*radius).sources(*sources),
                    Rc::as_ptr(command),
                ));
                continue;
            }
            let DrawCommand::RoundedRect {
                rect,
                color,
                radius,
                curvature,
                border,
                shadow: cast,
                gradient: fill,
                background: true,
                shadow_only,
            } = &**command
            else {
                continue;
            };
            // An inset shadow is cast over the fill, inside the member's own
            // box: it stays the member's, drawn over the merged shape with
            // what the member holds.
            if cast.is_some_and(|s| s.inset) {
                continue;
            }
            gradient |= fill.is_some();
            let into = member.get_or_insert(MergeMember {
                rect: *rect,
                radius: *radius,
                curvature: *curvature,
                color: Color::TRANSPARENT,
                border: None,
                placement: child.placement(),
                opacity: child.opacity,
            });
            match (border, cast) {
                // The frame a container draws over its fill.
                (Some(border), _) => into.border = Some(*border),
                // A further shadow, which a box draws as its fill again
                // beneath it: moved beneath the merged shape whole.
                (None, Some(_)) if *shadow_only => {
                    own_shadows.push((index, Rc::clone(command)));
                }
                (None, cast) => {
                    into.color = *color;
                    riding = *cast;
                }
            }
            replaced.push(Rc::as_ptr(command));
        }
        // A member nobody can see draws nothing, and must not pull its
        // neighbours' outline towards where it would be.
        let Some(member) = member.filter(|member| member.opacity > 0.0) else {
            continue;
        };
        let why = if gradient {
            Some(LeftOut::Gradient)
        } else if members.len() == MAX_MEMBERS {
            Some(LeftOut::TooMany)
        } else {
            None
        };
        if let Some(why) = why {
            left_out(why);
            continue;
        }
        taken[index] = replaced;
        shadows.append(&mut own_shadows);
        // The first shadow rides the fill's own rect, and has to be drawn on
        // its own now the fill is the merged shape's: beneath it, as a further
        // shadow is.
        if let Some(cast) = riding {
            shadows.push((
                index,
                Rc::new(DrawCommand::shadow_beneath(
                    member.rect,
                    member.color,
                    member.radius,
                    member.curvature,
                    cast,
                    None,
                )),
            ));
        }
        members.push(member);
        members_of.push(index);
        own_blurs.extend(blur.map(|(blur, command)| (index, command, blur)));
    }

    // Every member blurs, or the blurs stay where they are. Only then is one
    // that blurs otherwise than the first left out — it would have kept its
    // merge had the blurs not been merged.
    let mut blur = None;
    if let Some(&(_, _, first)) = own_blurs.first()
        && own_blurs.len() == members.len()
    {
        let odd: SmallVec<[usize; 2]> = own_blurs
            .iter()
            .filter(|(_, _, own)| *own != first)
            .map(|(child, _, _)| *child)
            .collect();
        for child in &odd {
            left_out(LeftOut::BlurRadius);
            taken[*child].clear();
        }
        if !odd.is_empty() {
            shadows.retain(|(child, _)| !odd.contains(child));
            let mut kept = members_of.iter().map(|child| !odd.contains(child));
            members.retain(|_| kept.next().unwrap_or(true));
            members_of.retain(|child| !odd.contains(child));
        }
        for (child, command, _) in own_blurs.iter().filter(|(_, _, own)| *own == first) {
            taken[*child].push(*command);
        }
        // In the first member's units, as its radius is. Told apart above by what
        // each declares, so one that scales as it is pressed stays merged.
        let carried = members
            .first()
            .map_or(1.0, |member| member.placement.extract_scale());
        let first = BackdropBlur {
            radius: first.radius * carried,
            ..first
        };
        blur = merged_blur(&members, merge, first);
    }

    Some(Gathered {
        blur,
        command: merged_shape(members, merge)?,
        shadows,
        taken,
        members_of,
        merge: *merge,
    })
}

/// The box a merged shape of `members` is drawn over, or `None` for none.
fn merged_bounds(members: &[MergeMember], distance: f32) -> Option<Rect> {
    let reach = |member: &MergeMember| member.placement.map_rect(member.rect);
    let bounds = members.iter().map(reach).reduce(union_of)?;
    // Where a smooth minimum of `k` lies at or below zero, `min(a, b)` is at
    // most `k / 4` — the most it ever takes off — so the neck never reaches
    // further than a quarter of the distance past the members' boxes.
    Some(bounds.outset(distance * 0.25))
}

/// One merged command of `members`, or `None` for none.
fn merged_shape(members: Vec<MergeMember>, merge: &MergeChildren) -> Option<Rc<DrawCommand>> {
    let bounds = merged_bounds(&members, merge.distance)?;
    Some(Rc::new(DrawCommand::MergedShape {
        members,
        distance: merge.distance,
        border: merge.border,
        shadows: merge.shadows,
        bounds,
    }))
}

/// `blur` cut to the merged outline of `members`, over the box the merged
/// shape is drawn over, or `None` for no member.
fn merged_blur(
    members: &[MergeMember],
    merge: &MergeChildren,
    blur: BackdropBlur,
) -> Option<Rc<DrawCommand>> {
    let rect = merged_bounds(members, merge.distance)?;
    let members = members
        .iter()
        .map(|member| MergeMember {
            color: Color::WHITE,
            border: None,
            ..*member
        })
        .collect();
    Some(Rc::new(DrawCommand::BackdropBlur {
        rect,
        sources: blur.sources,
        radius: blur.radius,
        shape: BlurShape::Merged(Rc::new(MergedOutline {
            members,
            distance: merge.distance,
        })),
    }))
}

/// The record the members of a merged shape continue at, or the end of them.
pub const NO_MERGE: u32 = u32::MAX;

/// One member as the shape shader reads it. Mirrors `MergeRecord` in
/// `shader.wgsl`, checked field for field by the test beside it.
#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct MergeRecord {
    /// `[x, y, width, height]` in the member's own space, logical pixels.
    pub rect: [f32; 4],
    /// `[top_left, top_right, bottom_right, bottom_left]`, in that space.
    pub radii: [f32; 4],
    /// Physical world pixels to that space, `[a, b, tx, c, d, ty]`.
    pub inverse: [f32; 6],
    pub curvature: f32,
    /// One unit of the member's own space, in physical pixels — so the
    /// members' distances are measured in one unit and can be compared. The
    /// geometric mean of the two axes, so under a scale that differs between
    /// them the distance is an approximation, as a lone shape's antialiasing
    /// already is.
    pub to_pixels: f32,
    /// Premultiplied, so a transparent member blends towards nothing rather
    /// than towards black.
    pub fill: [f32; 4],
    /// Premultiplied too.
    pub border_color: [f32; 4],
    /// In physical pixels; `0.0` for a member with no border.
    pub border_width: f32,
    /// The smooth minimum's reach, in physical pixels: the merge distance.
    pub smoothing: f32,
    /// The next member, or [`NO_MERGE`].
    pub next: u32,
    pub _pad: u32,
}

impl MergeRecord {
    /// `member`, placed by `world` (the merged command's world transform),
    /// at `opacity` and the surface's `scale`. `border` is the container's
    /// own, which stands in for the member's when there is one.
    ///
    /// `None` for a member whose placement collapsed: it has no inside, and
    /// no distance to be compared with the others' in.
    pub(crate) fn new(
        member: &MergeMember,
        world: &Transform,
        border: Option<Border>,
        opacity: f32,
        distance: f32,
        scale: f32,
    ) -> Option<Self> {
        let placement = world.then(&member.placement);
        let shape = PlacedShape::placed(member.rect, member.radius, member.curvature, placement);
        let inverse = shape.to_local(scale)?;
        let opacity = opacity * member.opacity;
        let premultiplied = |c: Color| c.scale_alpha(opacity).premultiplied();
        // Each length in the pixels of the space it was declared in: what is
        // the container's goes with the container, a member's own border with
        // the member.
        let to_pixels = scale * placement.extract_scale();
        let container_to_pixels = scale * world.extract_scale();
        let border = border
            .map(|b| b.scaled(container_to_pixels))
            .or(member.border.map(|b| b.scaled(to_pixels)));
        let r = member.rect;
        Some(Self {
            rect: [r.x, r.y, r.width, r.height],
            radii: member.radius.to_array(),
            inverse: inverse.data,
            curvature: member.curvature,
            to_pixels,
            fill: premultiplied(member.color),
            border_color: border.map_or([0.0; 4], |b| premultiplied(b.color)),
            border_width: border.map_or(0.0, |b| b.width),
            smoothing: distance.max(0.0) * container_to_pixels,
            next: NO_MERGE,
            _pad: 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::offset_of;

    /// The record is one layout written twice, here and in the shape shader,
    /// and a field read from the wrong bytes blends the wrong colour.
    #[test]
    fn the_shader_and_the_record_agree_field_for_field() {
        let rust = [
            ("rect", offset_of!(MergeRecord, rect)),
            ("radii", offset_of!(MergeRecord, radii)),
            ("inverse", offset_of!(MergeRecord, inverse)),
            ("curvature", offset_of!(MergeRecord, curvature)),
            ("to_pixels", offset_of!(MergeRecord, to_pixels)),
            ("fill", offset_of!(MergeRecord, fill)),
            ("border_color", offset_of!(MergeRecord, border_color)),
            ("border_width", offset_of!(MergeRecord, border_width)),
            ("smoothing", offset_of!(MergeRecord, smoothing)),
            ("next", offset_of!(MergeRecord, next)),
        ];
        let (wgsl, size) = super::super::gpu::instance_layout::wgsl_fields(
            "src/renderer/shader.wgsl",
            "MergeRecord",
        );
        assert_eq!(
            wgsl.iter()
                .map(|(name, offset)| (name.as_str(), *offset))
                .collect::<Vec<_>>(),
            rust
        );
        assert_eq!(size, size_of::<MergeRecord>());
    }

    /// The shader walks no more members than gather hands it; fewer, and it
    /// would drop the last of them without a word.
    #[test]
    fn the_shader_walks_every_member_gather_keeps() {
        let shader = include_str!("shader.wgsl");
        assert!(
            shader.contains(&format!("const MAX_MERGED: u32 = {MAX_MEMBERS}u;")),
            "`MAX_MERGED` in shader.wgsl is not `MAX_MEMBERS`"
        );
    }

    /// A length goes with the space it was declared in: the distance and the
    /// container's border with the container, a member's border with the
    /// member, whose own scale is no concern of the others'.
    #[test]
    fn each_length_is_carried_by_the_space_it_was_declared_in() {
        let member = MergeMember {
            rect: Rect::new(0.0, 0.0, 20.0, 20.0),
            radius: CornerRadii::uniform(4.0),
            curvature: 1.0,
            color: Color::RED,
            border: Some(Border::new(2.0, Color::BLUE)),
            placement: Transform::scale(3.0),
            opacity: 1.0,
        };
        let world = Transform::scale(2.0);
        let record =
            |border| MergeRecord::new(&member, &world, border, 1.0, 8.0, 1.5).expect("it has area");

        let own = record(None);
        assert_eq!((own.smoothing, own.border_width), (24.0, 18.0));
        let container = record(Some(Border::new(5.0, Color::RED)));
        assert_eq!((container.smoothing, container.border_width), (24.0, 15.0));
    }

    fn background(rect: Rect, color: Color, border: Option<Border>) -> Rc<DrawCommand> {
        Rc::new(DrawCommand::RoundedRect {
            rect,
            color,
            radius: CornerRadii::uniform(4.0),
            curvature: 1.0,
            border,
            shadow: None,
            gradient: None,
            background: true,
            shadow_only: false,
        })
    }

    fn child(at: (f32, f32), commands: &[Rc<DrawCommand>]) -> Rc<RenderNode> {
        let mut node = RenderNode::with_bounds(1, Rect::new(0.0, 0.0, 20.0, 20.0));
        node.local_transform = Transform::translate(at.0, at.1);
        node.commands.extend(commands.iter().cloned());
        Rc::new(node)
    }

    const MERGE: MergeChildren = MergeChildren {
        distance: 8.0,
        border: None,
        shadows: Shadows::none(),
    };

    fn members(gathered: &Gathered) -> &[MergeMember] {
        let DrawCommand::MergedShape { members, .. } = &*gathered.command else {
            panic!("gather builds a merged shape");
        };
        members
    }

    /// A container's fill and its border frame are two commands and one
    /// member, and the merged shape stands in for both.
    #[test]
    fn a_fill_and_its_frame_are_one_member() {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let fill = background(rect, Color::RED, None);
        let frame = background(
            rect,
            Color::TRANSPARENT,
            Some(Border::new(2.0, Color::BLUE)),
        );
        let mut group = RenderNode::new(0);
        group
            .children
            .push(child((10.0, 0.0), &[fill.clone(), frame.clone()]));

        let gathered = gather(&group, &MERGE, |_| panic!("nothing is left out")).unwrap();
        let [member] = members(&gathered) else {
            panic!("one child, one member");
        };
        assert_eq!(member.color, Color::RED);
        assert_eq!(member.border.map(|b| b.width), Some(2.0));
        assert_eq!(member.placement, Transform::translate(10.0, 0.0));
        assert_eq!(
            gathered.taken[0].to_vec(),
            vec![Rc::as_ptr(&fill), Rc::as_ptr(&frame)]
        );
    }

    /// A command a child did not mark as its background is not a member's —
    /// a selection band, a caret — and a child that marked nothing is not a
    /// member at all.
    #[test]
    fn only_what_a_child_marked_is_merged() {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let mut group = RenderNode::new(0);
        group.children.push(child(
            (0.0, 0.0),
            &[Rc::new(DrawCommand::rounded_rect(rect, Color::RED, 0.0))],
        ));
        assert!(gather(&group, &MERGE, |_| {}).is_none());
    }

    /// A gradient member keeps its background and is said so; the rest
    /// merge.
    #[test]
    fn a_gradient_member_is_left_out_and_reported() {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let gradient = Rc::new(DrawCommand::RoundedRect {
            rect,
            color: Color::RED,
            radius: CornerRadii::uniform(0.0),
            curvature: 1.0,
            border: None,
            shadow: None,
            gradient: Some(crate::renderer::Gradient {
                start_color: Color::RED,
                end_color: Color::BLUE,
                direction: crate::renderer::GradientDir::Horizontal,
            }),
            background: true,
            shadow_only: false,
        });
        let mut group = RenderNode::new(0);
        group.children.push(child((0.0, 0.0), &[gradient]));
        group
            .children
            .push(child((30.0, 0.0), &[background(rect, Color::GREEN, None)]));

        let mut told = Vec::new();
        let gathered = gather(&group, &MERGE, |why| told.push(why)).unwrap();
        assert_eq!(told, [LeftOut::Gradient]);
        assert_eq!(members(&gathered).len(), 1);
        assert_eq!(gathered.taken[0].len(), 0, "the gradient stays drawn");
        assert_eq!(gathered.taken[1].len(), 1);
    }

    /// A member at no opacity is not a member: it draws nothing, so it must
    /// not pull its neighbour's outline towards where it would be.
    #[test]
    fn an_invisible_child_does_not_shape_the_outline() {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let mut group = RenderNode::new(0);
        group
            .children
            .push(child((0.0, 0.0), &[background(rect, Color::GREEN, None)]));
        let mut faded = RenderNode::with_bounds(2, rect);
        faded.local_transform = Transform::translate(24.0, 0.0);
        faded.opacity = 0.0;
        faded.commands.push(background(rect, Color::GREEN, None));
        group.children.push(Rc::new(faded));

        let gathered = gather(&group, &MERGE, |_| panic!("nothing is reported")).unwrap();
        assert_eq!(members(&gathered).len(), 1);
        assert!(
            gathered.taken[1].is_empty(),
            "it is drawn as it was, at nothing"
        );
    }

    /// A merged shape without some of its members holds the rest, over their
    /// own bounds, and is nothing once none is left. Members are named by
    /// child, which a child that is no member at all does not upset.
    #[test]
    fn a_merged_shape_lets_members_go() {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let mut group = RenderNode::new(0);
        group.children.push(child((0.0, 0.0), &[]));
        for at in [0.0, 30.0, 60.0] {
            group
                .children
                .push(child((at, 0.0), &[background(rect, Color::GREEN, None)]));
        }
        let gathered = gather(&group, &MERGE, |_| panic!("nothing is left out")).unwrap();

        let rest = gathered.without(&[2]).0.expect("two members are left");
        let DrawCommand::MergedShape {
            members, bounds, ..
        } = &*rest
        else {
            panic!("a merged shape");
        };
        let at: Vec<_> = members.iter().map(|m| m.placement.tx()).collect();
        assert_eq!(at, [0.0, 60.0]);
        assert_eq!(*bounds, Rect::new(-2.0, -2.0, 84.0, 24.0));
        assert!(gathered.without(&[1, 2, 3]).0.is_none());
    }

    fn frosted(at: (f32, f32), radius: f32) -> Rc<RenderNode> {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        child(
            at,
            &[
                Rc::new(DrawCommand::BackdropBlur {
                    rect,
                    sources: crate::backdrop::BackdropSources::all(),
                    radius,
                    shape: BlurShape::Rounded {
                        corner_radii: CornerRadii::uniform(4.0),
                        curvature: 1.0,
                    },
                }),
                background(rect, Color::rgba(0.1, 0.1, 0.1, 0.5), None),
            ],
        )
    }

    fn outline(blur: &DrawCommand) -> (&MergedOutline, f32) {
        let DrawCommand::BackdropBlur {
            shape: BlurShape::Merged(outline),
            radius,
            ..
        } = blur
        else {
            panic!("a blur cut to the merged outline");
        };
        (outline, *radius)
    }

    /// Members that blur alike have one blur, cut to their merged outline over
    /// the box the merged shape is drawn over, and the merged commands stand
    /// in for each member's own blur as well as its fill.
    #[test]
    fn members_that_blur_alike_blur_as_one() {
        let mut group = RenderNode::new(0);
        group.children.push(frosted((0.0, 0.0), 24.0));
        group.children.push(frosted((26.0, 0.0), 24.0));

        let gathered = gather(&group, &MERGE, |_| panic!("nothing is left out")).unwrap();
        let blur = gathered.blur.as_deref().expect("the blurs are merged");
        let (outline, radius) = outline(blur);
        assert_eq!(radius, 24.0);
        assert_eq!(outline.members.len(), 2);
        assert_eq!(outline.distance, MERGE.distance);
        let DrawCommand::MergedShape { bounds, .. } = &*gathered.command else {
            unreachable!()
        };
        let DrawCommand::BackdropBlur { rect, .. } = blur else {
            unreachable!()
        };
        assert_eq!(rect, bounds);
        for (index, child) in group.children.iter().enumerate() {
            assert!(
                gathered.taken[index].contains(&Rc::as_ptr(&child.commands[0])),
                "member {index}'s own blur is still drawn"
            );
        }
    }

    /// A member's radius is in its own units, as it is drawn alone: scaled with
    /// the member, and once, however often the blur is cut again.
    #[test]
    fn a_merged_blur_is_carried_by_its_members_scale() {
        let mut group = RenderNode::new(0);
        for at in [0.0, 26.0, 52.0] {
            let mut member = frosted((at, 0.0), 24.0);
            Rc::get_mut(&mut member).unwrap().local_transform =
                Transform::translate(at, 0.0).then(&Transform::scale(0.5));
            group.children.push(member);
        }
        let gathered = gather(&group, &MERGE, |_| panic!("nothing is left out")).unwrap();
        assert_eq!(outline(gathered.blur.as_deref().unwrap()).1, 12.0);
        let rest = gathered.without(&[2]).1.expect("two members are left");
        assert_eq!(outline(&rest).1, 12.0);
    }

    /// A member whose blur differs from the first member's is drawn on its
    /// own, blur and all, and is said so; the rest blur as one.
    #[test]
    fn a_member_blurring_at_another_radius_is_left_out_and_reported() {
        let mut group = RenderNode::new(0);
        group.children.push(frosted((0.0, 0.0), 24.0));
        group.children.push(frosted((26.0, 0.0), 12.0));

        let mut told = Vec::new();
        let gathered = gather(&group, &MERGE, |why| told.push(why)).unwrap();
        assert_eq!(told, [LeftOut::BlurRadius]);
        assert_eq!(members(&gathered).len(), 1);
        assert!(
            gathered.taken[1].is_empty(),
            "it keeps its fill and its blur"
        );
        let (outline, radius) = outline(gathered.blur.as_deref().unwrap());
        assert_eq!((outline.members.len(), radius), (1, 24.0));
    }

    /// A member is left out for its radius only when the blurs are merged: with
    /// one that does not blur at all, nothing is, and every member keeps its
    /// place in the merged shape whatever order they come in.
    #[test]
    fn a_member_is_left_out_for_its_radius_only_when_the_blurs_merge() {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let plain = || child((52.0, 0.0), &[background(rect, Color::GREEN, None)]);
        for order in [[0, 1, 2], [2, 0, 1], [1, 2, 0]] {
            let mut group = RenderNode::new(0);
            for at in order {
                group.children.push(match at {
                    0 => frosted((0.0, 0.0), 24.0),
                    1 => frosted((26.0, 0.0), 12.0),
                    _ => plain(),
                });
            }
            let gathered = gather(&group, &MERGE, |why| panic!("{why:?} in {order:?}")).unwrap();
            assert!(gathered.blur.is_none());
            assert_eq!(members(&gathered).len(), 3, "in {order:?}");
        }
    }

    /// When a member does not blur at all, the blurs are not merged: each
    /// stays its member's own.
    #[test]
    fn a_member_without_a_blur_leaves_the_blurs_unmerged() {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let mut group = RenderNode::new(0);
        group.children.push(frosted((0.0, 0.0), 24.0));
        group
            .children
            .push(child((26.0, 0.0), &[background(rect, Color::GREEN, None)]));

        let gathered = gather(&group, &MERGE, |_| panic!("nothing is left out")).unwrap();
        assert!(gathered.blur.is_none());
        assert_eq!(members(&gathered).len(), 2);
        assert!(!gathered.taken[0].contains(&Rc::as_ptr(&group.children[0].commands[0])));
    }

    /// A member that lets go takes its part of the merged blur with it.
    #[test]
    fn a_merged_blur_lets_members_go() {
        let mut group = RenderNode::new(0);
        group.children.push(frosted((0.0, 0.0), 24.0));
        group.children.push(frosted((26.0, 0.0), 24.0));
        let gathered = gather(&group, &MERGE, |_| {}).unwrap();

        let (_, blur) = gathered.without(&[1]);
        let (outline, _) = outline(blur.as_deref().expect("one member is left"));
        assert_eq!(outline.members[0].placement, Transform::IDENTITY);
        assert!(gathered.without(&[0, 1]).1.is_none());
    }

    /// A neck's box spans the gap between two members close enough to join,
    /// as wide as what they have side by side — and two members further
    /// apart, or already meeting, have none.
    #[test]
    fn a_neck_is_boxed_between_the_members_it_joins() {
        let member = |x: f32, y: f32, height: f32| MergeMember {
            rect: Rect::new(0.0, 0.0, 20.0, height),
            radius: CornerRadii::uniform(0.0),
            curvature: 1.0,
            color: Color::WHITE,
            border: None,
            placement: Transform::translate(x, y),
            opacity: 1.0,
        };
        let necks = |members: Vec<MergeMember>| {
            MergedOutline {
                members,
                distance: 8.0,
            }
            .necks()
        };
        // 4 apart, which is half the distance: joined.
        assert_eq!(
            necks(vec![member(0.0, 0.0, 20.0), member(24.0, 6.0, 20.0)]),
            [Rect::new(20.0, 6.0, 4.0, 14.0)]
        );
        // 5 apart: two shapes.
        assert!(necks(vec![member(0.0, 0.0, 20.0), member(25.0, 0.0, 20.0)]).is_empty());
        // Overlapping: one shape with no neck to box.
        assert!(necks(vec![member(0.0, 0.0, 20.0), member(10.0, 0.0, 20.0)]).is_empty());
        // Apart on both axes: the box between their corners.
        assert_eq!(
            necks(vec![member(0.0, 0.0, 20.0), member(22.0, 22.0, 20.0)]),
            [Rect::new(20.0, 20.0, 2.0, 2.0)]
        );
    }

    /// Sixteen members merge and the seventeenth is drawn on its own.
    #[test]
    fn members_past_the_limit_are_drawn_on_their_own() {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let mut group = RenderNode::new(0);
        for i in 0..=MAX_MEMBERS {
            group.children.push(child(
                (i as f32 * 30.0, 0.0),
                &[background(rect, Color::GREEN, None)],
            ));
        }
        let mut told = Vec::new();
        let gathered = gather(&group, &MERGE, |why| told.push(why)).unwrap();
        assert_eq!(members(&gathered).len(), MAX_MEMBERS);
        assert_eq!(told, [LeftOut::TooMany]);
        assert_eq!(gathered.taken[MAX_MEMBERS].len(), 0);
    }

    /// The box a merged shape is drawn over covers its members and the
    /// quarter of the distance a neck can reach past them.
    #[test]
    fn the_bounds_cover_the_members_and_their_neck() {
        let rect = Rect::new(0.0, 0.0, 20.0, 20.0);
        let mut group = RenderNode::new(0);
        group
            .children
            .push(child((0.0, 0.0), &[background(rect, Color::GREEN, None)]));
        group
            .children
            .push(child((40.0, 10.0), &[background(rect, Color::GREEN, None)]));
        let gathered = gather(&group, &MERGE, |_| {}).unwrap();
        let DrawCommand::MergedShape { bounds, .. } = &*gathered.command else {
            unreachable!()
        };
        assert_eq!(*bounds, Rect::new(-2.0, -2.0, 64.0, 34.0));
    }

    /// A record carries the member's colours premultiplied by its opacity and
    /// the command's, and its lengths in physical pixels.
    #[test]
    fn a_record_is_premultiplied_and_scaled() {
        let member = MergeMember {
            rect: Rect::new(0.0, 0.0, 20.0, 10.0),
            radius: CornerRadii::uniform(5.0),
            curvature: 1.0,
            color: Color::rgba(1.0, 0.5, 0.0, 0.5),
            border: Some(Border::new(1.5, Color::BLUE)),
            placement: Transform::translate(4.0, 0.0),
            opacity: 0.5,
        };
        let record =
            MergeRecord::new(&member, &Transform::scale(2.0), None, 0.5, 12.0, 2.0).unwrap();
        assert_eq!(record.fill, [0.125, 0.0625, 0.0, 0.125]);
        assert_eq!(record.border_color, [0.0, 0.0, 0.25, 0.25]);
        assert_eq!(record.border_width, 6.0);
        assert_eq!(record.smoothing, 48.0);
        assert_eq!(record.to_pixels, 4.0, "the surface's scale and the world's");

        let framed = MergeRecord::new(
            &member,
            &Transform::IDENTITY,
            Some(Border::new(4.0, Color::RED)),
            1.0,
            0.0,
            1.0,
        )
        .unwrap();
        assert_eq!(framed.border_width, 4.0, "the container's border wins");

        let collapsed = MergeRecord::new(&member, &Transform::scale(0.0), None, 1.0, 0.0, 1.0);
        assert!(collapsed.is_none());
    }
}
