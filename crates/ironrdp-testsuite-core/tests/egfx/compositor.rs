//! Exercise completed frames with the same drawing and reservation commands as the EGFX client.

use std::borrow::Cow;

use ironrdp_egfx::compositor::{Compositor, MAX_COMPOSITOR_BYTES};
use ironrdp_egfx::pdu::{Color, PixelFormat, Point};
use ironrdp_pdu::geometry::ExclusiveRectangle;

const DESCRIPTOR_BYTES: usize = Compositor::DESCRIPTOR_BYTES;

fn rect(left: u16, top: u16, right: u16, bottom: u16) -> ExclusiveRectangle {
    ExclusiveRectangle {
        left,
        top,
        right,
        bottom,
    }
}

// oracle: mutant requiring another surface allocation to present a completed frame.
#[test]
fn a_full_repaint_borrows_pixels_even_when_only_the_descriptor_fits() {
    let mut c = Compositor::default();
    c.reset(64, 32);
    c.create_surface(1, 64, 32, PixelFormat::XRgb);
    let reserve = MAX_COMPOSITOR_BYTES - c.allocated_bytes() - DESCRIPTOR_BYTES;
    assert!(c.reserve_for_surface(1, reserve));
    c.map_surface(1, 0, 0);
    c.apply_bitmap(1, &rect(0, 0, 64, 32), &[0x42; 64 * 32 * 4]);
    c.end_frame();
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES);
    // A 64-byte cache store still cannot fit after giving up the descriptor.
    // Refusing the store must leave the borrowed repaint intact.
    c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 4));
    assert!(c.cache_entries().is_empty());
    {
        let mut views = c.drain_output_views();
        let update = views.next().unwrap();
        assert_eq!(update.region, rect(0, 0, 64, 32));
        assert_eq!(update.stride, 64 * 4);
        assert!(matches!(update.data, Cow::Borrowed(_)));
        assert_eq!(update.data.len(), 64 * 32 * 4);
        assert!(update.data.iter().all(|&v| v == 0x42));
        assert!(views.next().is_none());
    }
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES - DESCRIPTOR_BYTES);
    assert!(c.drain_output().is_empty());
}

// oracle: mutant treating the cropped row width as the surface stride.
// The translated output contains only source columns 1 and 2 on rows 1 and 2.
#[test]
fn a_clipped_subrectangle_keeps_the_surface_stride_but_no_final_padding() {
    let mut c = Compositor::default();
    c.reset(5, 4);
    c.create_surface(1, 5, 4, PixelFormat::XRgb);
    c.map_surface(1, 2, 1);
    c.end_frame();
    let _ = c.drain_output();
    let data: Vec<_> = (1..=12).flat_map(|pixel| [pixel; 4]).collect();
    c.apply_bitmap(1, &rect(1, 1, 5, 4), &data);
    assert!(c.drain_output_views().next().is_none());
    c.end_frame();
    let update = c.drain_output_views().next().unwrap();
    assert_eq!(update.region, rect(3, 2, 5, 4));
    assert_eq!(update.stride, 20);
    assert_eq!(update.data.len(), 28);
    assert_eq!(&update.data[..8], &data[..8]);
    assert_eq!(&update.data[20..], &data[16..24]);
}

// oracle: mutant using the translated right edge or the surface width as the packed row length.
#[test]
fn a_translated_snapshot_packs_adjacent_rows_before_the_next_write() {
    let mut c = Compositor::default();
    c.reset(10, 6);
    c.create_surface(1, 7, 5, PixelFormat::XRgb);
    c.map_surface(1, 1, 2);
    c.end_frame();
    let _ = c.drain_output();

    let data = [[1; 4], [2; 4], [3; 4], [4; 4], [5; 4], [6; 4]];
    let region = rect(1, 1, 4, 3);
    c.apply_bitmap(1, &region, data.as_flattened());
    c.end_frame();
    c.apply_bitmap(1, &region, &[9; 24]);

    let mut views = c.drain_output_views();
    let snapshot = views.next().unwrap();
    assert_eq!(snapshot.region, rect(2, 3, 5, 5));
    assert_eq!(snapshot.stride, 12);
    assert!(matches!(snapshot.data, Cow::Owned(_)));
    assert_eq!(snapshot.data.as_ref(), data.as_flattened());
    assert!(views.next().is_none());
}

// oracle: spec MS-RDPEGFX §3.3.5.12 (each EndFrame copies the updated mapped surfaces to the output).
// oracle: mutant reading frame one from frame two's modified or remapped canvas.
#[test]
fn an_unfinished_frame_cannot_change_committed_pixels_or_their_mapping() {
    let mut c = Compositor::default();
    c.reset(8, 4);
    c.create_surface(1, 4, 4, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.apply_bitmap(1, &rect(0, 0, 4, 4), &[1; 64]);
    c.end_frame();
    c.apply_bitmap(1, &rect(0, 0, 4, 4), &[2; 64]);
    c.end_frame();
    c.map_surface(1, 4, 0);
    c.apply_bitmap(1, &rect(0, 0, 4, 4), &[3; 64]);
    {
        let mut views = c.drain_output_views();
        for expected in [1, 2] {
            let view = views.next().unwrap();
            assert_eq!(view.region, rect(0, 0, 4, 4));
            assert_eq!(view.data.as_ref(), [expected; 64]);
        }
        assert!(views.next().is_none());
    }
    c.end_frame();
    c.delete_surface(1);
    let third = c.drain_output().pop().unwrap();
    assert_eq!(third.region, rect(4, 0, 8, 4));
    assert_eq!(third.data, [3; 64]);
    assert_eq!(c.allocated_bytes(), 0);
}

fn one_pixel_output_with_a_hidden_surface() -> Compositor {
    let mut c = Compositor::default();
    c.reset(1, 1);
    c.create_surface(1, 1, 1, PixelFormat::XRgb);
    c.create_surface(2, 1, 1, PixelFormat::XRgb);
    c.map_surface(2, 0, 0);
    c
}

fn check_cached_paint(mut c: Compositor) {
    c.end_frame();
    drop(c.drain_output_views());
    let reserve = MAX_COMPOSITOR_BYTES - c.allocated_bytes() - DESCRIPTOR_BYTES;
    assert!(c.reserve_for_surface(1, reserve));
    c.apply_bitmap(1, &rect(0, 0, 1, 1), &[1, 2, 3, 255]);
    c.end_frame();
    c.surface_to_cache(1, 7, 0, &rect(0, 0, 1, 1));
    c.release_reservation(reserve);
    c.cache_to_surface(7, 2, &[Point { x: 0, y: 0 }]);
    c.end_frame();
    let updates = c.drain_output();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].data, [1, 2, 3, 255]);
    assert_eq!(c.allocated_bytes(), 12);
}

// oracle: mutant retaining unmapped regions until the next drain.
#[test]
fn unmapped_regions_do_not_displace_a_later_cached_paint() {
    check_cached_paint(one_pixel_output_with_a_hidden_surface());
}

// oracle: mutant charging a mapped but entirely clipped region after EndFrame.
#[test]
fn offscreen_regions_do_not_displace_a_later_cached_paint() {
    let mut c = one_pixel_output_with_a_hidden_surface();
    c.map_surface(1, 1, 0);
    check_cached_paint(c);
}

// oracle: mutant keeping two ten-byte descriptors when the previous drain needed only eight pixel bytes.
#[test]
fn tiny_visible_changes_leave_room_for_a_later_cached_paint() {
    let mut c = Compositor::default();
    c.reset(2, 1);
    c.create_surface(1, 2, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());

    let reserve = MAX_COMPOSITOR_BYTES - c.allocated_bytes() - 2 * DESCRIPTOR_BYTES;
    assert!(c.reserve_for_surface(1, reserve));
    c.apply_bitmap(1, &rect(0, 0, 1, 1), &[1, 2, 3, 255]);
    c.apply_bitmap(1, &rect(1, 0, 2, 1), &[4, 5, 6, 255]);
    c.end_frame();
    c.surface_to_cache(1, 7, 0, &rect(0, 0, 1, 1));
    c.release_reservation(reserve);
    c.cache_to_surface(7, 1, &[Point { x: 1, y: 0 }]);
    c.end_frame();

    let updates = c.drain_output();
    assert_eq!(updates.len(), 3);
    assert_eq!(updates[0].data, [1, 2, 3, 255]);
    assert_eq!(updates[1].data, [4, 5, 6, 255]);
    assert_eq!(updates[2].region, rect(1, 0, 2, 1));
    assert_eq!(updates[2].data, [1, 2, 3, 255]);
    assert_eq!(c.allocated_bytes(), 12);
}

// oracle: mutant scaling after clipping changes the sampling coordinates.
// Expand each pixel into a 2 by 2 block, then take the top-left 3 by 3 pixels.
#[test]
fn scaled_views_sample_the_translated_surface_before_clipping() {
    let mut c = Compositor::default();
    c.reset(5, 4);
    c.create_surface(1, 2, 2, PixelFormat::XRgb);
    let [a, b, c1, d] = [[1, 2, 3, 255], [4, 5, 6, 255], [7, 8, 9, 255], [10, 11, 12, 255]];
    c.apply_bitmap(1, &rect(0, 0, 2, 2), [a, b, c1, d].as_flattened());
    c.end_frame();
    c.map_surface_scaled(1, 2, 1, 4, 4);
    c.end_frame();

    let mut views = c.drain_output_views();
    let view = views.next().unwrap();
    assert_eq!(view.region, rect(2, 1, 5, 4));
    assert_eq!(view.stride, 12);
    assert_eq!(view.data.as_ref(), [a, a, b, a, a, b, c1, c1, d].as_flattened());
    assert!(views.next().is_none());
}

fn assert_committed_pixels_survive(mutate: impl FnOnce(&mut Compositor)) {
    let mut c = Compositor::default();
    c.reset(3, 1);
    c.create_surface(1, 3, 1, PixelFormat::XRgb);
    c.create_surface(2, 1, 1, PixelFormat::XRgb);
    c.surface_to_cache(2, 7, 0, &rect(0, 0, 1, 1));
    c.map_surface(1, 0, 0);
    c.apply_bitmap(1, &rect(0, 0, 3, 1), &[1, 2, 3, 255].repeat(3));
    c.end_frame();
    mutate(&mut c);
    let mut views = c.drain_output_views();
    let view = views.next().unwrap();
    assert_eq!(view.region, rect(0, 0, 3, 1));
    assert_eq!(view.data.as_ref(), [1, 2, 3, 255].repeat(3));
    assert!(views.next().is_none());
}

// oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
#[test]
fn a_solid_fill_preserves_the_completed_frame() {
    assert_committed_pixels_survive(|c| {
        c.solid_fill(
            1,
            &Color {
                b: 9,
                g: 8,
                r: 7,
                xa: 0,
            },
            &[rect(0, 0, 1, 1)],
        )
    });
}

// oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
#[test]
fn a_surface_copy_preserves_the_completed_frame() {
    assert_committed_pixels_survive(|c| c.surface_to_surface(2, 1, &rect(0, 0, 1, 1), &[Point { x: 0, y: 0 }]));
}

// oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
#[test]
fn a_cache_paste_preserves_the_completed_frame() {
    assert_committed_pixels_survive(|c| c.cache_to_surface(7, 1, &[Point { x: 0, y: 0 }]));
}

// oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
#[test]
fn an_alpha_update_preserves_the_completed_frame() {
    assert_committed_pixels_survive(|c| {
        c.apply_alpha(1, &rect(0, 0, 1, 1), &[0x4C, 0x41, 0, 0, 128]).unwrap();
    });
}

// oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
#[test]
fn a_window_remap_preserves_the_completed_frame() {
    assert_committed_pixels_survive(|c| c.map_surface_to_window(1, 7, (1, 1), (1, 1)));
}

// oracle: spec MS-RDPEGFX §3.3.5.12 (the output receives the mapped pixels at EndFrame).
#[test]
fn a_surface_replacement_preserves_the_completed_frame() {
    assert_committed_pixels_survive(|c| c.create_surface(1, 1, 1, PixelFormat::XRgb));
}

// oracle: mutant accepting damage from a deleted surface when the replacement has none.
#[test]
fn a_refused_mapping_cannot_inherit_damage_from_the_deleted_surface() {
    let mut c = Compositor::default();
    c.reset(4, 2);
    c.create_surface(1, 4, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.delete_surface(1);
    c.create_surface(1, 2, 2, PixelFormat::XRgb);
    // The pending 4x1 row is the only descriptor that fits.
    assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - c.allocated_bytes()));
    c.map_surface(1, 0, 0);
    c.end_frame();
    assert!(c.drain_output_views().next().is_none());
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES - DESCRIPTOR_BYTES);
}

// oracle: mutant projecting an old 16-byte row through the new eight-byte stride.
#[test]
fn recycled_surface_id_does_not_reuse_a_wider_pending_row() {
    let mut c = Compositor::default();
    c.reset(4, 2);
    c.create_surface(1, 4, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.delete_surface(1);
    c.create_surface(1, 2, 2, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.apply_bitmap(1, &rect(0, 0, 2, 2), &[7; 16]);
    c.end_frame();
    {
        let mut views = c.drain_output_views();
        let update = views.next().unwrap();
        assert_eq!(update.region, rect(0, 0, 2, 2));
        assert_eq!(update.stride, 8);
        assert_eq!(update.data.as_ref(), &[7; 16]);
        assert!(views.next().is_none());
    }
    assert_eq!(c.allocated_bytes(), 16);
}

// oracle: mutant treating a covering rectangle from a deleted surface as a duplicate.
#[test]
fn a_covering_row_on_the_deleted_canvas_cannot_hide_the_next_mapping() {
    let mut c = Compositor::default();
    c.reset(4, 1);
    c.create_surface(1, 4, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.create_surface(1, 1, 1, PixelFormat::XRgb);
    c.map_surface(1, 2, 0);
    c.end_frame();
    let first = c.drain_output();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].region, rect(2, 0, 3, 1));

    // The next frame starts at index zero even though this surface had to ignore an earlier row in the first one.
    c.apply_bitmap(1, &rect(0, 0, 1, 1), &[9; 4]);
    c.end_frame();
    let next = c.drain_output();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].data, [9; 4]);
    assert_eq!(c.allocated_bytes(), 4);
}

// oracle: mutant retaining an old paint or discarding its neighbor when the ID is replaced.
#[test]
fn replacing_a_surface_keeps_sibling_paints_in_order() {
    let mut c = Compositor::default();
    c.reset(4, 2);
    c.create_surface(1, 4, 2, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.create_surface(2, 1, 1, PixelFormat::XRgb);
    c.map_surface(2, 3, 1);
    c.create_surface(1, 2, 1, PixelFormat::XRgb);
    c.map_surface(1, 1, 0);
    c.end_frame();
    let updates = c.drain_output();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].region, rect(3, 1, 4, 2));
    assert_eq!(updates[1].region, rect(1, 0, 3, 1));
    assert_eq!(c.allocated_bytes(), 12);
}

// oracle: mutant retaining an optional unpaid descriptor beside a committed window.
#[test]
fn a_window_snapshot_can_leave_too_little_space_for_a_desktop_view() {
    let mut c = Compositor::default();
    c.reset(6, 1);
    c.create_surface(1, 6, 1, PixelFormat::XRgb);
    c.create_surface(2, 2, 2, PixelFormat::XRgb);
    let resident = MAX_COMPOSITOR_BYTES - 2 * DESCRIPTOR_BYTES;
    assert!(c.reserve_for_surface(1, resident - c.allocated_bytes()));
    c.map_surface(1, 0, 0);
    c.map_surface_to_window(2, 7, (2, 2), (2, 2));
    c.end_frame();
    assert!(c.drain_output_views().next().is_none());
    assert_eq!(c.allocated_bytes(), resident + 16);
    assert_eq!(c.drain_window_updates().len(), 1);
    assert_eq!(c.allocated_bytes(), resident);
}

// oracle: mutant allowing a post-commit cache allocation to displace an owned repaint.
#[test]
fn later_cache_writes_cannot_displace_a_committed_frame() {
    let mut c = Compositor::default();
    c.reset(8, 8);
    c.create_surface(1, 8, 8, PixelFormat::XRgb);
    // Enough room for the snapshot and a later one-pixel change, but not a 4x4 tile.
    let reserve = MAX_COMPOSITOR_BYTES - c.allocated_bytes() - 8 * 8 * 4 - DESCRIPTOR_BYTES;
    assert!(c.reserve_for_surface(1, reserve));
    c.map_surface(1, 0, 0);
    c.apply_bitmap(1, &rect(0, 0, 8, 8), &[1; 8 * 8 * 4]);
    c.end_frame();
    c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 4));
    c.apply_bitmap(1, &rect(0, 0, 1, 1), &[2; 4]);
    c.end_frame();
    let updates = c.drain_output();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].data, [1; 8 * 8 * 4]);
    assert_eq!(updates[1].data, [2; 4]);
    assert!(c.cache_entries().is_empty());
    assert_eq!(c.allocated_bytes(), reserve + 8 * 8 * 4);
}

const MIXED_RESIDENT: usize = MAX_COMPOSITOR_BYTES - 28;

fn mixed_snapshot(map: impl FnOnce(&mut Compositor)) -> Compositor {
    let mut c = Compositor::default();
    c.reset(2, 2);
    c.create_surface(1, 1, 1, PixelFormat::XRgb);
    c.create_surface(2, 2, 2, PixelFormat::XRgb);
    // Either sixteen-byte snapshot fits after retiring both descriptors.
    assert!(c.reserve_for_surface(1, MIXED_RESIDENT - c.allocated_bytes()));
    map(&mut c);
    c.end_frame();
    c
}

fn desktop_first() -> Compositor {
    mixed_snapshot(|c| {
        c.map_surface_scaled(1, 0, 0, 2, 2);
        c.map_surface_to_window(2, 7, (2, 2), (2, 2));
    })
}

fn window_first() -> Compositor {
    mixed_snapshot(|c| {
        c.map_surface_to_window(2, 7, (2, 2), (2, 2));
        c.map_surface_scaled(1, 0, 0, 2, 2);
    })
}

// oracle: mutant admitting every window before considering scaled desktop views.
#[test]
fn desktop_view_reserves_space_before_a_later_window() {
    let mut c = desktop_first();
    assert_eq!(
        c.drain_output_views().map(|view| view.data.len()).collect::<Vec<_>>(),
        [16]
    );
    assert!(c.drain_window_updates().is_empty());
    assert_eq!(c.allocated_bytes(), MIXED_RESIDENT);
}

// oracle: mutant admitting every window before considering owned desktop updates.
#[test]
fn owned_desktop_reserves_space_before_a_later_window() {
    let mut c = desktop_first();
    let updates = c.drain_output();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].data.len(), 16);
    assert!(c.drain_window_updates().is_empty());
    assert_eq!(c.allocated_bytes(), MIXED_RESIDENT);
}

// oracle: mutant preferring scaled desktop views to an earlier window.
#[test]
fn earlier_window_leaves_no_room_for_a_desktop_view() {
    let mut c = window_first();
    assert!(c.drain_output_views().next().is_none());
    assert_eq!(c.drain_window_updates().len(), 1);
    assert_eq!(c.allocated_bytes(), MIXED_RESIDENT);
}

// oracle: mutant preferring owned desktop updates to an earlier window.
#[test]
fn earlier_window_leaves_no_room_for_an_owned_desktop_update() {
    let mut c = window_first();
    assert!(c.drain_output().is_empty());
    assert_eq!(c.drain_window_updates().len(), 1);
    assert_eq!(c.allocated_bytes(), MIXED_RESIDENT);
}

// oracle: mutant reserving only the descriptors when the full repaint does not fit.
#[test]
fn partial_snapshot_admission_survives_a_cache_store_and_a_write() {
    let mut c = Compositor::default();
    c.reset(16, 1);
    c.create_surface(1, 16, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());
    // Admit 32 bytes, skip 20.
    // A 16-byte tile would fit alongside two descriptors but must not displace the first 32-byte strip.
    let resident = MAX_COMPOSITOR_BYTES - 44;
    assert!(c.reserve_for_surface(1, resident - c.allocated_bytes()));
    c.apply_bitmap(1, &rect(0, 0, 8, 1), &[1; 32]);
    c.apply_bitmap(1, &rect(10, 0, 15, 1), &[2; 20]);
    c.end_frame();
    c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 1));
    c.apply_bitmap(1, &rect(0, 0, 1, 1), &[3; 4]);
    c.end_frame();

    let updates = c.drain_output();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].region, rect(0, 0, 8, 1));
    assert_eq!(updates[0].data, [1; 32]);
    assert_eq!(updates[1].data, [3; 4]);
    assert!(c.cache_entries().is_empty());
    assert_eq!(c.allocated_bytes(), resident);
}

// With 44 bytes available at EndFrame, only the second strip fits as a copy.
// Evicting the cache tile returns four bytes per pixel before the next command.
fn after_tile_eviction(width: u16) -> Compositor {
    let mut c = Compositor::default();
    c.reset(24, 1);
    c.create_surface(1, 24, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());
    c.surface_to_cache(1, 7, 123, &rect(0, 0, width, 1));
    assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - 44 - c.allocated_bytes()));
    c.apply_bitmap(1, &rect(0, 0, 12, 1), &[1; 48]);
    c.apply_bitmap(1, &rect(14, 0, 22, 1), &[2; 32]);
    c.end_frame();
    c.evict_cache_entry(7);
    c
}

// oracle: mutant an earlier skipped strip takes the space reserved for a later one.
#[test]
fn partial_snapshot_admission_cannot_change_after_cache_eviction() {
    // 60 bytes can hold either strip, but cannot hold both.
    let mut c = after_tile_eviction(4);
    let updates = c.drain_output();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].region, rect(14, 0, 22, 1));
    assert_eq!(updates[0].data, [2; 32]);
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES - 60);
}

// oracle: mutant a cache eviction frees enough bytes for both strips, but the earlier one never gets copied.
#[test]
fn freed_cache_space_preserves_a_borrowed_strip_before_the_next_write() {
    // 92 bytes can hold both copies and the pending descriptor.
    let mut c = after_tile_eviction(12);
    let first = rect(0, 0, 12, 1);
    c.apply_bitmap(1, &first, &[3; 48]);
    let updates = c.drain_output();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].region, first);
    assert_eq!(updates[0].data, [1; 48]);
    assert_eq!(updates[1].region, rect(14, 0, 22, 1));
    assert_eq!(updates[1].data, [2; 32]);
    assert_snapshots_returned_once(&mut c);
}

// oracle: mutant recovering a strip prevents the next write from recording damage.
#[test]
fn recovering_a_strip_cannot_displace_the_next_frame() {
    // 80 bytes can hold both strips, but no further descriptor.
    let mut c = after_tile_eviction(9);
    let first = rect(0, 0, 12, 1);
    c.apply_bitmap(1, &first, &[3; 48]);
    c.end_frame();
    let updates = c.drain_output();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].region, rect(14, 0, 22, 1));
    assert_eq!(updates[0].data, [2; 32]);
    assert_eq!(updates[1].region, first);
    assert_eq!(updates[1].data, [3; 48]);
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES - 80);
}

// oracle: mutant releasing space after reclamation lets a second optional snapshot trigger another queue scan.
#[test]
fn optional_snapshots_can_be_reclaimed_only_once_between_drains() {
    let mut c = after_tile_eviction(12);
    let strip = rect(0, 0, 12, 1);
    c.apply_bitmap(1, &strip, &[3; 48]);

    // Reserving 16 bytes reclaims the first copy and leaves 44 bytes for the next 48-byte strip.
    assert!(c.reserve_for_surface(1, 16));
    c.end_frame();
    c.release_reservation(16);
    c.apply_bitmap(1, &strip, &[4; 48]);
    let updates = c.drain_output();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].data, [2; 32]);

    // The same 44-byte limit in a fresh queue allows recovery again.
    assert!(c.reserve_for_surface(1, 48));
    c.end_frame();
    c.release_reservation(48);
    c.apply_bitmap(1, &strip, &[5; 48]);
    let updates = c.drain_output();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].data, [4; 48]);
}

// oracle: mutant reclaiming an optional copy after reset already returned its bytes.
#[test]
fn a_reset_cannot_reclaim_a_discarded_snapshot_twice() {
    let mut c = after_tile_eviction(12);
    c.apply_bitmap(1, &rect(0, 0, 12, 1), &[3; 48]);
    c.reset(24, 1);
    assert_snapshots_returned_once(&mut c);
}

// oracle: mutant a drain or reset releases optional pixels but a later reservation can reclaim them again.
fn assert_snapshots_returned_once(c: &mut Compositor) {
    // Eviction left 92 bytes and the unfinished frame still needs its descriptor.
    let available = 92 - DESCRIPTOR_BYTES;
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES - available);
    assert!(!c.reserve_for_surface(1, available + 1));
    assert!(c.reserve_for_surface(1, available));
}

// oracle: mutant releasing a recovered copy for a cache allocation that cannot fit even after reclamation.
#[test]
fn refusing_an_oversized_tile_preserves_recovered_pixels() {
    let mut c = after_tile_eviction(12);
    c.apply_bitmap(1, &rect(0, 0, 12, 1), &[3; 48]);
    c.surface_to_cache(1, 8, 123, &rect(0, 0, 24, 1));
    assert!(c.cache_entries().is_empty());
    let mut views = c.drain_output_views();
    assert_eq!(views.next().unwrap().data.as_ref(), [1; 48]);
    assert_eq!(views.next().unwrap().data.as_ref(), [2; 32]);
    assert!(views.next().is_none());
    drop(views);
    assert_snapshots_returned_once(&mut c);
}

// oracle: mutant letting borrowed rows exhaust the work limit before an admitted final pixel.
#[test]
fn extra_row_views_leave_work_for_a_later_admitted_repaint() {
    let pixels = vec![0; 512 * 512 * 4];
    let mut c = Compositor::default();
    c.reset(513, 512);
    c.create_surface(1, 513, 512, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());
    let resident = MAX_COMPOSITOR_BYTES - 4096;
    assert!(c.reserve_for_surface(1, resident - c.allocated_bytes()));
    // A complete set of overlapping 1 MiB views would use the entire work allowance.
    // Only the final pixel fits as a snapshot.
    for _ in 0..128 {
        c.apply_bitmap(1, &rect(0, 0, 512, 512), &pixels);
        c.apply_bitmap(1, &rect(1, 0, 513, 512), &pixels);
    }
    c.apply_bitmap(1, &rect(0, 0, 1, 1), &[0; 4]);
    c.end_frame();
    {
        let mut views = c.drain_output_views();
        for _ in 0..255 {
            assert_eq!(views.next().unwrap().region.bottom, 512);
        }
        assert_eq!(views.next().unwrap().region, rect(0, 0, 1, 1));
        assert!(views.next().is_none());
    }
    assert_eq!(c.allocated_bytes(), resident);
}

// oracle: mutant snapshotting when len == free discards both completed repaints.
#[test]
fn a_cache_tile_that_exactly_fits_keeps_completed_rows() {
    let mut c = Compositor::default();
    c.reset(16, 1);
    c.create_surface(1, 16, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());
    // Leave room for two descriptors and a one-pixel tile, but neither 28-byte copy.
    let resident = MAX_COMPOSITOR_BYTES - 2 * DESCRIPTOR_BYTES - 4;
    assert!(c.reserve_for_surface(1, resident - c.allocated_bytes()));
    let left = rect(0, 0, 7, 1);
    let right = rect(9, 0, 16, 1);
    c.apply_bitmap(1, &left, &[5; 28]);
    c.apply_bitmap(1, &right, &[6; 28]);
    c.end_frame();
    c.surface_to_cache(1, 7, 123, &rect(0, 0, 1, 1));

    assert_eq!(c.cache_entries().first().unwrap().data, [5, 5, 5, 255]);
    let updates: Vec<_> = c.drain_output_views().collect();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].region, left);
    assert_eq!(updates[0].data.as_ref(), [5; 28]);
    assert_eq!(updates[1].region, right);
    assert_eq!(updates[1].data.as_ref(), [6; 28]);
    assert_eq!(c.allocated_bytes(), resident + 4);
}

// Both views fit in 28 bytes, but only the last pixel can be copied.
fn frame_with_only_the_last_pixel_admitted_for_copy() -> Compositor {
    let mut c = Compositor::default();
    c.reset(16, 1);
    c.create_surface(1, 16, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());
    let resident = MAX_COMPOSITOR_BYTES - 28;
    assert!(c.reserve_for_surface(1, resident - c.allocated_bytes()));
    c.apply_bitmap(1, &rect(0, 0, 12, 1), &[5; 48]);
    c.apply_bitmap(1, &rect(15, 0, 16, 1), &[6; 4]);
    c.end_frame();
    c
}

// oracle: mutant refusing a cache store to keep an optional unscaled descriptor.
#[test]
fn extra_row_views_yield_to_a_cache_store_that_previously_fit() {
    let mut c = frame_with_only_the_last_pixel_admitted_for_copy();
    // The 16-byte tile fits beside the admitted four-byte snapshot, but cannot coexist with two ten-byte descriptors.
    c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 1));
    let updates = c.drain_output();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].data, [6; 4]);
    assert_eq!(c.cache_entries().first().unwrap().data, [5, 5, 5, 255].repeat(4));
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES - 28 + 16);
}

// oracle: mutant reclaiming descriptors only if the copy leaves spare bytes.
#[test]
fn a_cache_tile_can_use_the_last_byte_recovered_by_copying() {
    let mut c = frame_with_only_the_last_pixel_admitted_for_copy();
    // The four-byte copy and this 24-byte tile fit exactly.
    c.surface_to_cache(1, 7, 123, &rect(0, 0, 6, 1));
    assert_eq!(c.cache_entries().first().unwrap().data, [5, 5, 5, 255].repeat(6));
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES);
    let updates = c.drain_output();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].region, rect(15, 0, 16, 1));
    assert_eq!(updates[0].data, [6; 4]);
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES - 4);
}

// oracle: mutant discarding a view even when doing so cannot save the cache store.
#[test]
fn an_unaffordable_cache_tile_keeps_both_completed_repaints() {
    let mut c = frame_with_only_the_last_pixel_admitted_for_copy();
    c.surface_to_cache(1, 7, 123, &rect(0, 0, 7, 1));
    assert!(c.cache_entries().is_empty());
    let updates: Vec<_> = c.drain_output_views().collect();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].data.as_ref(), [5; 48]);
    assert_eq!(updates[1].data.as_ref(), [6; 4]);
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES - 28);
}

// The second surface starts after another surface's first descriptor.
fn two_surfaces_with_the_first_mapped() -> Compositor {
    let mut c = Compositor::default();
    c.reset(2, 1);
    c.create_surface(1, 1, 1, PixelFormat::XRgb);
    c.create_surface(2, 1, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c
}

// oracle: mutant keeping an unmapped paint's old index when it becomes visible in a new frame.
#[test]
fn a_previously_unmapped_surface_can_lead_the_next_desktop_frame() {
    let mut c = two_surfaces_with_the_first_mapped();
    c.apply_bitmap(2, &rect(0, 0, 1, 1), &[1, 2, 3, 255]);
    c.end_frame();
    drop(c.drain_output_views());

    c.map_surface(2, 1, 0);
    c.end_frame();
    let updates: Vec<_> = c.drain_output_views().collect();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].region, rect(1, 0, 2, 1));
    assert_eq!(updates[0].data.as_ref(), [1, 2, 3, 255]);
}

// oracle: mutant retaining a clipped surface's index until its first successful projection.
#[test]
fn a_previously_clipped_surface_can_lead_the_next_desktop_frame() {
    let mut c = two_surfaces_with_the_first_mapped();
    c.map_surface(2, 2, 0);
    c.end_frame();
    drop(c.drain_output_views());

    c.map_surface(2, 1, 0);
    c.end_frame();
    let updates = c.drain_output();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].region, rect(1, 0, 2, 1));
}

// oracle: mutant updating the first descriptor index only for desktop mappings.
#[test]
fn a_remoteapp_window_can_lead_the_next_frame_after_a_desktop_paint() {
    let mut c = two_surfaces_with_the_first_mapped();
    c.map_surface_to_window(2, 7, (1, 1), (1, 1));
    c.end_frame();
    drop(c.drain_output_views());
    assert_eq!(c.drain_window_updates().len(), 1);

    c.apply_bitmap(2, &rect(0, 0, 1, 1), &[4, 5, 6, 255]);
    c.end_frame();
    let updates = c.drain_window_updates();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0].window_id, 7);
    assert_eq!(updates[0].data, [4, 5, 6, 255]);
}

fn partially_visible_desktop(visible: bool) -> Compositor {
    let mut c = Compositor::default();
    c.reset(8, 4);
    c.create_surface(1, 2, 1, PixelFormat::XRgb);
    c.create_surface(2, 3, 2, PixelFormat::XRgb);
    c.map_surface(1, 8, 0);
    c.end_frame();
    drop(c.drain_output_views());
    for _ in 0..16 {
        c.apply_bitmap(1, &rect(0, 0, 1, 1), &[0; 4]);
        c.apply_bitmap(1, &rect(1, 0, 2, 1), &[0; 4]);
    }
    if visible {
        c.map_surface(2, 2, 1);
    }
    c
}

// oracle: mutant keeping the descriptor allocation after every region was clipped.
#[test]
fn end_frame_releases_storage_for_a_fully_clipped_frame() {
    let mut c = partially_visible_desktop(false);
    c.end_frame();
    assert_eq!(c.committed_storage_bytes(), 0);
    assert_eq!(c.allocated_bytes(), 32);
    assert!(c.drain_output_views().next().is_none());
}

// oracle: mutant freeing only a completely empty descriptor list.
#[test]
fn end_frame_keeps_only_paid_storage_for_a_partly_clipped_frame() {
    let mut c = partially_visible_desktop(true);
    c.end_frame();
    assert_eq!(c.allocated_bytes(), 32 + 24);
    assert!(c.committed_storage_bytes() <= 24);
    {
        let mut views = c.drain_output_views();
        let visible = views.next().unwrap();
        assert_eq!(visible.region, rect(2, 1, 5, 3));
        assert!(matches!(visible.data, Cow::Borrowed(_)));
        assert!(views.next().is_none());
    }
    assert_eq!(c.allocated_bytes(), 32);
}

// oracle: mutant counting the descriptor and snapshot reservations twice.
#[test]
fn descriptor_and_snapshot_bytes_share_one_reservation() {
    let mut c = Compositor::default();
    c.reset(7, 1);
    c.create_surface(1, 8, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());

    // Two disjoint three-pixel strips reserve 24 bytes in total.
    // The descriptors live in that same space until the next mutation.
    // A third descriptor falls outside the output and must be released.
    c.apply_bitmap(1, &rect(0, 0, 3, 1), &[1; 12]);
    c.apply_bitmap(1, &rect(4, 0, 7, 1), &[2; 12]);
    c.apply_bitmap(1, &rect(7, 0, 8, 1), &[3; 4]);
    assert!(c.allocated_bytes() > 32 + 24);
    c.end_frame();
    assert_eq!(c.allocated_bytes(), 32 + 24);
    assert!(c.committed_storage_bytes() <= 24);
    {
        let mut updates = c.drain_output_views();
        for color in [1, 2] {
            let update = updates.next().unwrap();
            assert!(matches!(update.data, Cow::Borrowed(_)));
            assert_eq!(update.data.as_ref(), [color; 12]);
        }
        assert!(updates.next().is_none());
    }
    assert_eq!(c.allocated_bytes(), 32);
}

// oracle: mutant keep committed desktop rows or throw away the dirty regions in an unfinished frame.
#[test]
fn reset_keeps_pending_surface_drawing_and_releases_committed_desktop_storage() {
    let mut c = partially_visible_desktop(true);
    let pending = c.allocated_bytes();
    c.reset(5, 4);
    assert_eq!(c.allocated_bytes(), pending);
    c.end_frame();
    assert!(c.committed_storage_bytes() > 0);
    c.reset(4, 4);
    assert_eq!(c.committed_storage_bytes(), 0);
    // Only the two surfaces (2 by 1 and 3 by 2) remain.
    assert_eq!(c.allocated_bytes(), 32);
}

// oracle: mutant keep owned desktop snapshots beyond reset or release a queued RemoteApp update.
#[test]
fn reset_discards_the_desktop_snapshot_but_keeps_the_window() {
    let mut c = partially_visible_desktop(true);
    c.end_frame();
    c.map_surface_to_window(2, 7, (3, 2), (3, 2));
    c.end_frame();
    assert!(c.snapshot_storage_bytes() > 0);
    c.reset(5, 4);
    assert_eq!(c.snapshot_storage_bytes(), 0);
    assert_eq!(c.allocated_bytes(), 32 + 24);
    let windows = c.drain_window_updates();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].window_id, 7);
    assert_eq!(windows[0].data.len(), 24);
    assert_eq!(c.allocated_bytes(), 32);
}

// oracle: mutant releasing a discarded frame's descriptors or snapshots from surviving cache bytes.
#[test]
fn draining_after_a_reset_preserves_the_retained_cache_charge() {
    let mut c = Compositor::default();
    c.reset(4, 4);
    c.create_surface(1, 4, 4, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.surface_to_cache(1, 7, 123, &rect(0, 0, 4, 4));
    c.end_frame();

    c.reset(2, 2);
    assert_eq!(c.drain_output_views().count(), 0);
    assert_eq!(c.cache_entries()[0].data.len(), 64);
    assert_eq!(c.allocated_bytes(), 128);
    c.evict_cache_entry(7);
    assert_eq!(c.allocated_bytes(), 64);
    c.delete_surface(1);
    assert_eq!(c.allocated_bytes(), 0);
}

// oracle: mutant snapshotting a borrow-only repaint on an empty EndFrame.
#[test]
fn an_empty_frame_preserves_a_repaint_that_only_fits_as_borrowed_rows() {
    let mut c = Compositor::default();
    c.reset(4, 4);
    c.create_surface(1, 4, 4, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());
    // Leave room for a descriptor but no copy of the 64-byte surface.
    let resident = MAX_COMPOSITOR_BYTES - DESCRIPTOR_BYTES;
    assert!(c.reserve_for_surface(1, resident - c.allocated_bytes()));
    c.apply_bitmap(1, &rect(0, 0, 4, 4), &[7; 64]);
    c.end_frame();
    c.end_frame();

    {
        let mut views = c.drain_output_views();
        let view = views.next().unwrap();
        assert_eq!(view.region, rect(0, 0, 4, 4));
        assert!(matches!(view.data, Cow::Borrowed(_)));
        assert_eq!(view.data.as_ref(), [7; 64]);
        assert!(views.next().is_none());
    }
    assert_eq!(c.allocated_bytes(), resident);
}

// oracle: mutant forcing a desktop copy because a sibling needs scaling or a window drain.
#[test]
fn a_mixed_frame_borrows_only_the_unscaled_output_in_paint_order() {
    let mut c = Compositor::default();
    c.reset(8, 8);
    c.create_surface(1, 8, 8, PixelFormat::XRgb);
    c.create_surface(2, 1, 1, PixelFormat::XRgb);
    c.create_surface(3, 1, 1, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.map_surface_scaled(2, 1, 1, 2, 2);
    c.map_surface_to_window(3, 42, (1, 1), (1, 1));
    c.apply_bitmap(1, &rect(3, 3, 4, 4), &[7; 4]);
    let held = c.allocated_bytes();
    assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - held - 20));
    c.end_frame();
    {
        let mut views = c.drain_output_views();
        let desktop = views.next().unwrap();
        assert_eq!(desktop.region, rect(0, 0, 8, 8));
        assert!(matches!(desktop.data, Cow::Borrowed(_)));
        let scaled = views.next().unwrap();
        assert_eq!(scaled.region, rect(1, 1, 3, 3));
        assert!(matches!(scaled.data, Cow::Owned(_)));
        assert_eq!(scaled.stride, 8);
        assert_eq!(scaled.data.len(), 16);
        let last = views.next().unwrap();
        assert_eq!(last.region, rect(3, 3, 4, 4));
        assert_eq!(last.data.as_ref(), [7; 4]);
        assert!(matches!(last.data, Cow::Borrowed(_)));
        assert!(views.next().is_none());
    }
    let windows = c.drain_window_updates();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].window_id, 42);
}

// oracle: mutant releasing only one descriptor before each window snapshot.
#[test]
fn retiring_window_descriptors_can_pay_for_the_first_snapshot() {
    let mut c = Compositor::default();
    c.create_surface(1, 8, 9, PixelFormat::XRgb);
    c.map_surface_to_window(1, 7, (8, 9), (8, 9));
    c.end_frame();
    drop(c.drain_window_updates());

    c.apply_bitmap(1, &rect(0, 0, 8, 8), &[0; 256]);
    for index in 0..63 {
        let x = (index % 2) * 7;
        c.apply_bitmap(1, &rect(x, 8, x + 1, 9), &[0; 4]);
    }
    // Together the retiring descriptors cover 256 + 63 * 4 bytes.
    assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - c.allocated_bytes()));
    let resident = MAX_COMPOSITOR_BYTES - 64 * DESCRIPTOR_BYTES;
    c.end_frame();
    let windows = c.drain_window_updates();
    assert_eq!(windows.len(), 64);
    assert_eq!(windows[0].data.len(), 256);
    assert_eq!(c.allocated_bytes(), resident);
}

// oracle: mutant ignoring earlier snapshots or scaled views when charging the next view.
#[test]
fn scaled_views_share_the_allocation_budget_with_live_snapshots() {
    let mut c = Compositor::default();
    c.reset(6, 4);
    c.create_surface(1, 3, 2, PixelFormat::XRgb);
    c.map_surface_scaled(1, 0, 0, 6, 4);
    c.end_frame();
    // Leave exactly one scaled column (2 x 4 pixels) alongside the full 6 x 4 snapshot.
    // Both dirty descriptors fit in that space.
    assert!(c.reserve_for_surface(1, MAX_COMPOSITOR_BYTES - c.allocated_bytes() - 32));
    c.apply_bitmap(1, &rect(0, 0, 1, 2), &[0; 8]);
    c.apply_bitmap(1, &rect(2, 0, 3, 2), &[0; 8]);
    c.end_frame();
    {
        let views: Vec<_> = c.drain_output_views().collect();
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].region, rect(0, 0, 6, 4));
        assert_eq!(views[1].region, rect(0, 0, 2, 4));
        assert_eq!(views[0].data.len() + views[1].data.len(), 96 + 32);
    }
    assert_eq!(c.allocated_bytes(), MAX_COMPOSITOR_BYTES - 96 - 32);
}

// oracle: mutant failing to debit the earlier snapshot or each overlapping view.
#[test]
fn overlapping_views_and_snapshots_share_one_output_work_limit() {
    let pixels = vec![0; 512 * 512 * 4];
    let mut c = Compositor::default();
    // Each region covers one MiB.
    // Alternate columns to avoid containment.
    c.reset(513, 512);
    c.create_surface(1, 513, 512, PixelFormat::XRgb);
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());
    c.apply_bitmap(1, &rect(0, 0, 512, 512), &pixels);
    c.end_frame();
    for _ in 0..130 {
        c.apply_bitmap(1, &rect(0, 0, 512, 512), &pixels);
        c.apply_bitmap(1, &rect(1, 0, 513, 512), &pixels);
    }
    c.end_frame();
    let mut views = c.drain_output_views();
    assert!(matches!(views.next().unwrap().data, Cow::Owned(_)));
    assert_eq!(views.count(), 255);
}

// oracle: mutant discarding the earlier snapshot or retaining a partially drained frame.
#[test]
fn mixed_snapshots_and_views_drain_once_in_wire_order() {
    let mut c = Compositor::default();
    c.reset(8, 4);
    c.create_surface(1, 4, 4, PixelFormat::XRgb);
    c.map_surface_scaled(1, 0, 0, 8, 4);
    c.end_frame();
    c.map_surface(1, 2, 0);
    c.end_frame();
    {
        let mut views = c.drain_output_views();
        let first = views.next().unwrap();
        assert_eq!(first.region, rect(0, 0, 8, 4));
        assert_eq!(first.stride, 32);
        assert!(matches!(first.data, Cow::Owned(_)));
        let second = views.next().unwrap();
        assert_eq!(second.region, rect(2, 0, 6, 4));
        assert!(matches!(second.data, Cow::Borrowed(_)));
        assert!(views.next().is_none());
    }
    c.map_surface(1, 0, 0);
    c.end_frame();
    drop(c.drain_output_views());
    assert!(c.drain_output_views().next().is_none());
    assert_eq!(c.allocated_bytes(), 4 * 4 * 4);
}
