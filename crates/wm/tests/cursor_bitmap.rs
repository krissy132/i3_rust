//! Real-server tests for core cursor bitmap uploads.
//!
//! A core X11 cursor is built from two depth-one pixmaps. These tests use the
//! same upload helper as the window manager, read the pixmaps back with
//! `GetImage`, and verify the bits the server actually stored. In particular,
//! they catch the inversion that occurs when an `XY_BITMAP` graphics context
//! keeps its default foreground/background values.

mod common;

#[cfg(not(unix))]
#[test]
fn cursor_bitmap_tests_require_unix() {
    println!("{}", common::SKIP_MSG);
    assert_ne!(
        std::env::consts::FAMILY,
        "unix",
        "the X11 cursor bitmap tests must only be compiled on Unix"
    );
}

#[cfg(unix)]
mod unix {
    use crate::common::{Client, Xvfb};
    use i3neu_wm::x11::create_cursor_bitmap_pixmaps;
    use x11rb::NONE;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, Drawable, ImageFormat, ImageOrder, Pixmap};

    fn white() -> [u8; 4] {
        [0xff, 0xff, 0xff, 0xff]
    }

    fn black() -> [u8; 4] {
        [0x00, 0x00, 0x00, 0xff]
    }

    fn transparent_white() -> [u8; 4] {
        [0xff, 0xff, 0xff, 0x00]
    }

    fn partially_transparent_white() -> [u8; 4] {
        [0xff, 0xff, 0xff, 0x80]
    }

    fn flatten(pixels: &[[u8; 4]]) -> Vec<u8> {
        pixels
            .iter()
            .flat_map(|pixel| pixel.iter().copied())
            .collect()
    }

    /// Read one depth-one pixmap back and return one boolean per pixel.
    fn read_pixels(client: &Client, pixmap: Pixmap, width: u16, height: u16) -> Vec<bool> {
        let reply = client
            .conn()
            .get_image(
                ImageFormat::XY_PIXMAP,
                Drawable::from(pixmap),
                0,
                0,
                width,
                height,
                1,
            )
            .expect("request cursor pixmap image")
            .reply()
            .expect("receive cursor pixmap image");
        assert_eq!(reply.depth, 1, "cursor pixmaps must have depth one");
        assert_eq!(reply.visual, NONE, "a pixmap readback has no visual");

        let setup = client.conn().setup();
        let unit_bits = usize::from(setup.bitmap_format_scanline_unit);
        let pad_bits = usize::from(setup.bitmap_format_scanline_pad);
        assert!(matches!(unit_bits, 8 | 16 | 32));
        assert!(matches!(pad_bits, 8 | 16 | 32));
        assert!(pad_bits >= unit_bits && pad_bits % unit_bits == 0);

        let units_per_row = usize::from(width).div_ceil(pad_bits) * pad_bits / unit_bits;
        let bytes_per_row = units_per_row * (unit_bits / 8);
        assert!(
            reply.data.len() >= bytes_per_row * usize::from(height),
            "GetImage returned {} bytes for a {width}x{height} bitmap; expected at least {}",
            reply.data.len(),
            bytes_per_row * usize::from(height)
        );

        let least_significant_bit =
            u8::from(setup.bitmap_format_bit_order) == u8::from(ImageOrder::LSB_FIRST);
        let least_significant_byte =
            u8::from(setup.image_byte_order) == u8::from(ImageOrder::LSB_FIRST);
        let unit_bytes = unit_bits / 8;
        let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height));

        for y in 0..height {
            for x in 0..width {
                let unit_index = usize::from(x) / unit_bits;
                let unit_offset = usize::from(y) * bytes_per_row + unit_index * unit_bytes;
                let mut unit = 0u32;
                for byte_index in 0..unit_bytes {
                    let shift = if least_significant_byte {
                        byte_index * 8
                    } else {
                        (unit_bytes - 1 - byte_index) * 8
                    };
                    unit |= u32::from(reply.data[unit_offset + byte_index]) << shift;
                }
                let bit_index = usize::from(x) % unit_bits;
                let target_bit = if least_significant_bit {
                    bit_index
                } else {
                    unit_bits - 1 - bit_index
                };
                pixels.push(unit & (1u32 << target_bit) != 0);
            }
        }

        pixels
    }

    #[test]
    fn server_stores_white_black_and_transparency_without_inverting_them() {
        let xvfb = Xvfb::start().expect("Xvfb must be available for cursor bitmap tests");
        let client = Client::connect(&xvfb);
        let rgba = [
            white(),
            black(),
            transparent_white(),
            partially_transparent_white(),
            white(),
            black(),
            transparent_white(),
            partially_transparent_white(),
        ];
        let rgba = flatten(&rgba);
        let pixmaps = create_cursor_bitmap_pixmaps(client.conn(), client.root, 4, 2, &rgba)
            .expect("upload cursor bitmaps");

        let source = read_pixels(&client, pixmaps.source(), 4, 2);
        let mask = read_pixels(&client, pixmaps.mask(), 4, 2);
        assert_eq!(
            source,
            vec![true, false, false, true, true, false, false, true],
            "the source pixmap must preserve bright/dark pixels and must not invert"
        );
        assert_eq!(
            mask,
            vec![true, true, false, true, true, true, false, true],
            "the mask pixmap must mark every non-transparent pixel visible and every transparent pixel hidden"
        );

        pixmaps.free(client.conn());
    }

    #[test]
    fn server_keeps_source_and_mask_pixmaps_independent() {
        let xvfb = Xvfb::start().expect("Xvfb must be available for cursor bitmap tests");
        let client = Client::connect(&xvfb);
        let rgba = [black(), white()];
        let rgba = flatten(&rgba);
        let pixmaps = create_cursor_bitmap_pixmaps(client.conn(), client.root, 2, 1, &rgba)
            .expect("upload cursor bitmaps");

        let source = read_pixels(&client, pixmaps.source(), 2, 1);
        let mask = read_pixels(&client, pixmaps.mask(), 2, 1);
        assert_eq!(source, vec![false, true]);
        assert_eq!(
            mask,
            vec![true, true],
            "the mask must not inherit the source bitmap's bright/dark choice"
        );

        pixmaps.free(client.conn());
    }

    #[test]
    fn server_handles_widths_that_are_not_multiples_of_eight() {
        let xvfb = Xvfb::start().expect("Xvfb must be available for cursor bitmap tests");
        let client = Client::connect(&xvfb);
        let mut rgba = vec![black(); 13];
        rgba[0] = white();
        rgba[12] = white();
        let rgba = flatten(&rgba);
        let pixmaps = create_cursor_bitmap_pixmaps(client.conn(), client.root, 13, 1, &rgba)
            .expect("upload cursor bitmaps");

        let source = read_pixels(&client, pixmaps.source(), 13, 1);
        let mask = read_pixels(&client, pixmaps.mask(), 13, 1);
        let expected_source = vec![
            true, false, false, false, false, false, false, false, false, false, false, false, true,
        ];
        assert_eq!(source, expected_source);
        assert_eq!(mask, vec![true; 13]);

        pixmaps.free(client.conn());
    }

    #[test]
    fn server_handles_a_one_pixel_cursor() {
        let xvfb = Xvfb::start().expect("Xvfb must be available for cursor bitmap tests");
        let client = Client::connect(&xvfb);
        let rgba = flatten(&[white()]);
        let pixmaps = create_cursor_bitmap_pixmaps(client.conn(), client.root, 1, 1, &rgba)
            .expect("upload one-pixel cursor bitmaps");

        assert_eq!(read_pixels(&client, pixmaps.source(), 1, 1), vec![true]);
        assert_eq!(read_pixels(&client, pixmaps.mask(), 1, 1), vec![true]);

        pixmaps.free(client.conn());
    }

    #[test]
    fn invalid_dimensions_and_pixel_data_are_rejected_before_upload() {
        let xvfb = Xvfb::start().expect("Xvfb must be available for cursor bitmap tests");
        let client = Client::connect(&xvfb);

        assert!(
            create_cursor_bitmap_pixmaps(client.conn(), client.root, 0, 1, &[]).is_err(),
            "a zero-width cursor must be rejected"
        );
        assert!(
            create_cursor_bitmap_pixmaps(client.conn(), client.root, 1, 0, &[]).is_err(),
            "a zero-height cursor must be rejected"
        );
        assert!(
            create_cursor_bitmap_pixmaps(client.conn(), client.root, 1025, 1, &[]).is_err(),
            "an over-wide cursor must be rejected"
        );
        assert!(
            create_cursor_bitmap_pixmaps(client.conn(), client.root, 1, 1025, &[]).is_err(),
            "an over-tall cursor must be rejected"
        );
        assert!(
            create_cursor_bitmap_pixmaps(client.conn(), client.root, 2, 1, &[0xff; 4]).is_err(),
            "truncated RGBA data must be rejected"
        );
        assert!(
            create_cursor_bitmap_pixmaps(
                client.conn(),
                client.root,
                1,
                1,
                &[0xff, 0xff, 0xff, 0x00],
            )
            .is_err(),
            "a completely transparent cursor must be rejected"
        );
    }
}
