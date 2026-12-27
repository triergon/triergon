//! One event from its text to its images: evaluated, shaped, laid out, drawn
//! and clipped by the stages of the sibling modules.
//! Translated from libass 0.17.5 (see `docs/provenance.md`).

use triergon_core::{Budget, BudgetVec, Result, WorkBudget};
use triergon_raster::compat::libass::{Clip as ClipRect, ClipFrame, FrameScale};
use triergon_raster::{Matrix, Rect};

use super::bitmaps::{Combined, Painter};
use super::collisions::{self, EventBox};
use super::fonts::{Fonts, Library};
use super::geometry::{CacheLimits, Geometry, Scales};
use super::images::{self, ClipMask, Clipping, Image};
use super::layout::{Input, Layout, Room, Sources};
use super::outlines::Outlines;
use super::placement::{Anchor, Placer, Runs, apply_fade};
use super::shaping::{Shaped, Shaper, Shaping};
use super::text::{DrawingText, Evaluated, Text};
use crate::{BorderStyle, Context, EventState, Script, charge};

/// Cached fonts and glyphs plus scratch reused for each event.
#[derive(Debug)]
pub(super) struct Pipeline {
    pub(super) budget: Budget,
    library: Library,
    outlines: Outlines,
    shaper: Shaper,
    painter: Painter,
    text: Text,
    shaped: Shaped,
    layout: Layout,
    runs: Runs,
    combined: BudgetVec<Combined>,
    /// The images of the events rendered since the frame began.
    pub(super) event_images: BudgetVec<Image>,
}

impl Pipeline {
    pub(super) fn new(budget: &Budget, fonts: &Fonts, work: &mut WorkBudget) -> Result<Self> {
        Ok(Self {
            budget: budget.clone(),
            library: Library::new(budget, fonts, work)?,
            outlines: Outlines::new(budget),
            shaper: Shaper::new(budget),
            painter: Painter::new(budget, triergon_raster::Limits::default()),
            text: Text::new(budget),
            shaped: Shaped::new(budget),
            layout: Layout::new(budget),
            runs: Runs::new(budget),
            combined: BudgetVec::new(budget),
            event_images: BudgetVec::new(budget),
        })
    }

    /// Registers the script's fonts, forgets the last frame's events and cuts
    /// the caches to `limits`.
    pub(super) fn begin_frame(
        &mut self,
        script: &Script,
        limits: &CacheLimits,
        work: &mut WorkBudget,
    ) -> Result<()> {
        self.library
            .register_embedded(script.id(), script.fonts(), work)?;
        self.library.begin_frame(limits.fonts)?;
        // Only the last frame's images can pin values during the cut.
        self.layout.release();
        self.combined.clear();
        self.event_images.clear();
        self.painter.cut(limits);
        self.outlines.cut(limits.outlines);
        Ok(())
    }

    /// The event's images appended to the frame's, and its box; `None` when
    /// libass renders nothing for it.
    pub(super) fn render_event(
        &mut self,
        script: &Script,
        index: usize,
        now: i64,
        geometry: &Geometry<'_>,
        work: &mut WorkBudget,
    ) -> Result<Option<EventBox>> {
        let event = &script.events()[index];
        if event.style >= script.styles().len() {
            return Ok(None);
        }
        charge(
            work,
            event
                .effect()
                .map_or(0, <[u8]>::len)
                .saturating_add(event.text().len()),
        )?;
        let mut context = Context::new(script, event, now, geometry.layout_res)?;
        let scales = geometry.scales(
            context.state().explicit,
            script.info().scaled_border_and_shadow,
        );
        let Some(evaluated) = self.text.read(
            &mut context,
            event.text(),
            &mut self.library,
            &scales,
            geometry.par,
            work,
        )?
        else {
            return Ok(None);
        };
        if self.text.chars().is_empty() {
            return Ok(None);
        }
        let room = Room {
            geometry,
            scales: &scales,
            margins: event.margins.or(evaluated.style.margins),
            elapsed: now.wrapping_sub(event.start),
        };
        let area = self.draw(script, &evaluated, &room, work)?;
        let begin = self.event_images.len();
        self.event_images(script, &evaluated, &room, area, work)?;
        self.combined.clear();
        self.painter.settle();
        self.outlines.settle();
        Ok(Some(EventBox::new(
            index,
            event,
            &evaluated.state,
            area,
            begin..self.event_images.len(),
        )))
    }

    fn draw(
        &mut self,
        script: &Script,
        evaluated: &Evaluated<'_>,
        room: &Room<'_>,
        work: &mut WorkBudget,
    ) -> Result<collisions::Rect> {
        let text = &self.text;
        // Shaping and layout pass over the characters a fixed number of
        // times; font fallback, shaping, outlines and the line rebalancing
        // charge their own work.
        charge(work, text.chars().len().saturating_mul(16))?;
        let shaping = Shaping::new(evaluated.last.encoding, script.info());
        self.shaper
            .shape(text, &mut self.library, &shaping, work, &mut self.shaped)?;
        let input = Input {
            text,
            evaluated,
            shaped: &self.shaped,
            shaping: &shaping,
        };
        let sources = Sources {
            library: &self.library,
            outlines: &mut self.outlines,
            limits: script.limits(),
        };
        self.layout.lay_out(&input, sources, room, work)?;
        let geometry = room.geometry;
        let anchor = Anchor::new(geometry, &evaluated.state, room.margins, &self.layout);
        self.runs.place(text, &self.shaped, &self.layout)?;
        let placer = Placer::new(
            text,
            &self.shaped,
            &self.layout,
            &anchor,
            geometry,
            room.scales,
        );
        let frame = FrameScale {
            blur: room.scales.blur,
            border: room.scales.border,
            pixel_aspect: geometry.par,
        };
        self.painter.draw(
            &self.runs,
            &placer,
            &frame,
            &mut self.outlines,
            &mut self.combined,
            work,
        )?;
        Ok(anchor.event_box(&self.layout, geometry.par))
    }

    /// Places opaque boxes before clipped shadows, borders and fills.
    fn event_images(
        &mut self,
        script: &Script,
        evaluated: &Evaluated<'_>,
        room: &Room<'_>,
        area: collisions::Rect,
        work: &mut WorkBudget,
    ) -> Result<()> {
        let geometry = room.geometry;
        let opaque_background = evaluated.last.border_style == BorderStyle::BACKGROUND_BOX;
        if opaque_background
            && let Some(image) =
                background(geometry, evaluated, room.scales, area, &self.budget, work)?
        {
            self.event_images.try_push(image)?;
        }
        let clipping = clipping(geometry, &evaluated.state);
        let mask = self.vector_clip(geometry, &evaluated.state, room.scales, script, work)?;
        images::text_images(
            &self.combined,
            &clipping,
            !opaque_background,
            mask.as_ref(),
            &self.budget,
            work,
            &mut self.event_images,
        )
    }

    /// A contourless drawing gives an empty clip. It cuts away everything
    /// for a regular clip and leaves everything for an inverse clip.
    fn vector_clip(
        &mut self,
        geometry: &Geometry<'_>,
        state: &EventState<'_>,
        scales: &Scales,
        script: &Script,
        work: &mut WorkBudget,
    ) -> Result<Option<ClipMask>> {
        let Some(clip) = state.vector_clip else {
            return Ok(None);
        };
        let drawing = DrawingText {
            text: clip.drawing,
            scale: clip.scale,
            baseline: 0,
        };
        let Some(outline) = self.outlines.drawing(&drawing, script.limits(), work)? else {
            return Ok(None);
        };
        let w = crate::drawing_scale(drawing.scale);
        let margins = geometry.canvas.settings.margins;
        let matrix = Matrix([
            [
                scales.screen[0] * w,
                0.0,
                f64::from(margins.left.wrapping_mul(64)),
            ],
            [
                0.0,
                scales.screen[1] * w,
                f64::from(margins.top.wrapping_mul(64)),
            ],
            [0.0, 0.0, 1.0],
        ]);
        Ok(self
            .painter
            .draw_shape(&outline, &matrix, work)?
            .map(|bitmap| ClipMask {
                bitmap,
                inverse: clip.inverse,
            }))
    }
}

/// The box of a `BorderStyle` 4 event around its collision box and
/// positive shadow, in the faded back colour.
fn background(
    geometry: &Geometry<'_>,
    evaluated: &Evaluated<'_>,
    scales: &Scales,
    event: collisions::Rect,
    budget: &Budget,
    work: &mut WorkBudget,
) -> Result<Option<Image>> {
    let size = |shadow: f64, scale: f64| {
        if shadow > 0.0 {
            (shadow * scale).round() as i32
        } else {
            0
        }
    };
    let last = &evaluated.last;
    let (sx, sy) = (
        size(last.shadow_x, scales.border[0]),
        size(last.shadow_y, scales.border[1]),
    );
    let area = Rect::new(
        event.x0.wrapping_sub(sx),
        event.y0.wrapping_sub(sy),
        event.x1.wrapping_add(sx),
        event.y1.wrapping_add(sy),
    );
    let colour = apply_fade(last.colours.back, evaluated.state.fade);
    let canvas = geometry.canvas;
    images::background(area, (canvas.width, canvas.height), colour, budget, work)
}

fn clipping(geometry: &Geometry<'_>, state: &EventState<'_>) -> Clipping {
    let canvas = geometry.canvas;
    let explicit = state.explicit;
    let clip = state.clip;
    let mut rect = if explicit || !canvas.settings.use_margins {
        let x = |v: i32| geometry.x_pos_scaled(f64::from(v)).round() as i32;
        let y = |v: i32| geometry.y_pos(f64::from(v)).round() as i32;
        let mut r = Rect::new(x(clip.x0), y(clip.y0), x(clip.x1), y(clip.y1));
        if explicit {
            let margins = canvas.settings.margins;
            let (zx, zy) = (margins.left, margins.top);
            r.x_min = r.x_min.max(zx);
            r.y_min = r.y_min.max(zy);
            r.x_max = r.x_max.min(zx.wrapping_add(canvas.content.0));
            r.y_max = r.y_max.min(zy.wrapping_add(canvas.content.1));
        }
        r
    } else {
        Rect::new(0, 0, canvas.width, canvas.height)
    };
    if let Some(scroll) = state.scroll
        && let Some((y0, y1)) = scroll.band
    {
        rect.y_min = rect.y_min.max(geometry.y_pos(f64::from(y0)).round() as i32);
        rect.y_max = rect.y_max.min(geometry.y_pos(f64::from(y1)).round() as i32);
    }
    let (px, py) = geometry.play_res;
    Clipping {
        clip: ClipRect {
            rect,
            inverse: clip.inverse,
        },
        frame: ClipFrame {
            width: canvas.width,
            height: canvas.height,
            content: Rect::new(
                geometry.x_pos_scaled(0.0) as i32,
                geometry.y_pos(0.0) as i32,
                geometry.x_pos_scaled(f64::from(px)) as i32,
                geometry.y_pos(f64::from(py)) as i32,
            ),
        },
    }
}
