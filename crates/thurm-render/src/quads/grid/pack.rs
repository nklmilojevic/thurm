use super::{Batch, Grid, Layers, Quad};
use crate::{
    frame::{Plan, Source},
    pass::Texture,
    submit::Draw,
};
use std::{mem::MaybeUninit, ptr};

impl Plan {
    fn valid_sources(&self, host: &[Quad], textures: &[*const Texture]) -> bool {
        let mut quads = 0;
        let mut images = 0;
        for run in self.runs() {
            let offset = match run.source {
                Source::Rows => continue,
                Source::Host(offset) => offset,
                Source::Images { offset, texture } => {
                    if texture > textures.len() || run.count > textures.len() - texture {
                        return false;
                    }
                    images += run.count;
                    offset
                }
            };
            if offset > host.len() || run.count > host.len() - offset {
                return false;
            }
            quads += run.count;
        }
        quads == host.len() && images == textures.len() && textures.iter().all(|t| !t.is_null())
    }
}

fn copy_batch(batch: &Batch, y: f32, dest: &mut [MaybeUninit<Quad>], offsets: &mut Layers) {
    for (layer, start) in [
        (&batch.backgrounds, &mut offsets.backgrounds),
        (&batch.glyphs, &mut offsets.glyphs),
        (&batch.decorations, &mut offsets.decorations),
    ] {
        let end = *start + layer.len();
        for (slot, quad) in dest[*start..end].iter_mut().zip(layer) {
            let out = slot.write(*quad);
            out.rect[1] = quad.rect[1] + y;
        }
        *start = end;
    }
}

impl Grid {
    pub(super) fn pack(
        &self,
        dest: &mut [MaybeUninit<Quad>],
        host: &[Quad],
        textures: &[*const Texture],
        draws: &mut [MaybeUninit<Draw>],
        staged: bool,
    ) -> bool {
        let Some(plan) = &self.plan else { return false };
        if dest.len() != plan.info.quads
            || draws.len() != plan.info.segments
            || !plan.valid_sources(host, textures)
        {
            return false;
        }
        // The benchmark can stage the exact same frame in ordinary memory.
        let mut scratch = Vec::new();
        let out = if staged {
            if scratch.try_reserve_exact(dest.len()).is_err() {
                return false;
            }
            &mut scratch.spare_capacity_mut()[..dest.len()]
        } else {
            &mut *dest
        };
        let mut segments = draws.iter_mut();
        for run in plan.runs() {
            let source = match run.source {
                Source::Host(offset) | Source::Images { offset, .. } => Some(offset),
                Source::Rows => None,
            };
            if let Some(offset) = source {
                let from = &host[offset..offset + run.count];
                out[run.start..run.start + run.count].write_copy_of_slice(from);
            }
            let mut emit = |start, count, texture| {
                segments
                    .next()
                    .expect("one segment per planned draw")
                    .write(Draw {
                        start,
                        count,
                        texture,
                        clip: run.clip,
                        kind: run.kind,
                    });
            };
            if let Source::Images { texture, .. } = run.source {
                for (i, &image) in textures[texture..texture + run.count].iter().enumerate() {
                    emit(run.start + i, 1, image);
                }
            } else {
                emit(run.start, run.count, ptr::null());
            }
        }

        // The extra slot is painted first for peek, last for exposed band rows.
        let first = if self.input.peek { self.input.rows } else { 0 };
        let mut offsets = plan.starts;
        for i in (first..self.batches.len()).chain(0..first) {
            let placement = self.placements[i];
            let batch = &self.batches[i];
            if placement.grid {
                copy_batch(batch, placement.grid_y, out, &mut offsets[0]);
            }
            if placement.band {
                copy_batch(batch, placement.band_y, out, &mut offsets[1]);
            }
        }
        debug_assert_eq!(segments.len(), 0);
        if staged {
            dest.copy_from_slice(&scratch.spare_capacity_mut()[..dest.len()]);
        }
        true
    }
}
