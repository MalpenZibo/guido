//! A widget that counts what lays it out, for the tests that say how many
//! times a layout places each of its children.

use std::cell::Cell;
use std::rc::Rc;

use crate::layout::{Constraints, Size};
use crate::tree::LayoutCtx;
use crate::widgets::Widget;

/// A leaf `natural` long and `deep` across, that can be squeezed to
/// `least` and counts what lays it out.
pub(crate) struct Counted {
    natural: f32,
    least: f32,
    deep: f32,
    counts: Counts,
}

/// What a [`Counted`] has been laid out by since the last reset: `placed`
/// for each layout that places it, `ran` for every layout at all, a read or
/// a measure included.
#[derive(Clone, Default)]
pub(crate) struct Counts {
    pub(crate) placed: Rc<Cell<u32>>,
    pub(crate) ran: Rc<Cell<u32>>,
}

impl Counts {
    pub(crate) fn reset(&self) {
        self.placed.set(0);
        self.ran.set(0);
    }
}

pub(crate) fn counted(natural: f32, least: f32, deep: f32) -> (Counted, Counts) {
    let counts = Counts::default();
    let widget = Counted {
        natural,
        least,
        deep,
        counts: counts.clone(),
    };
    (widget, counts)
}

impl Widget for Counted {
    fn layout(&mut self, ctx: &mut LayoutCtx, constraints: Constraints) -> Size {
        let Counts { placed, ran } = &self.counts;
        ran.set(ran.get() + 1);
        if !ctx.sizing() && !ctx.measuring() {
            placed.set(placed.get() + 1);
        }
        ctx.set_minimum(Size::new(self.least, self.deep));
        constraints.constrain(Size::new(self.natural, self.deep))
    }

    fn paint(&self, _: &mut crate::renderer::PaintContext) {}
}
