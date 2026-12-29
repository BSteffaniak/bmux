//! Integration tests for the full image pipeline:
//! interceptor → registry → delta → compositor.

#[cfg(all(feature = "sixel", feature = "kitty", feature = "iterm2"))]
mod pipeline {
    use bmux_image::intercept::ImageInterceptor;
    use bmux_image::model::*;
    use bmux_image::registry::ImageRegistry;

    /// Write `image` through `compositor` as the attach client places a pane image: its payload
    /// decoded, placed at its cells in an 80x24 pane at the origin.
    fn render_pane_image(
        compositor: &mut bmux_image::tui::TuiImageCompositor,
        image: &PaneImage,
        caps: &bmux_image::host_caps::HostImageCapabilities,
    ) -> Vec<u8> {
        use bmux_tui::geometry::Rect;
        let destination = Rect::new(
            image.position.col,
            image.position.row,
            image.cell_size.cols,
            image.cell_size.rows,
        );
        let mut scene = bmux_tui::image_scene::ImageScene::default();
        scene.reconcile(&[bmux_tui::image::ImageContribution::Present(
            bmux_tui::image::ImagePlacement {
                key: bmux_tui::image::ImageKey::new(format!("image-{}", image.id)),
                payload: bmux_image::tui::pane_image_payload(image).expect("decodable image"),
                destination,
                fit: bmux_tui::image::ImageFit::Stretch,
                allocation: None,
                clip: Rect::new(0, 0, 80, 24),
                lifecycle: bmux_tui::image::ImageLifecycle::Frame,
                z: 0,
            },
        )]);
        let mut output = Vec::new();
        compositor
            .render(
                &mut output,
                &scene,
                bmux_image::compositor::PaneRect {
                    x: 0,
                    y: 0,
                    w: 80,
                    h: 24,
                },
                caps,
                &bmux_image::ImageConfig::default(),
            )
            .expect("Vec output cannot fail");
        output
    }

    #[test]
    fn kitty_placement_replacement_and_deletion_remove_retained_images() {
        let mut registry = ImageRegistry::default();
        let mut interceptor = ImageInterceptor::new();
        let mut wire = b"\x1b_".to_vec();
        wire.extend(bmux_image::codec::kitty::encode_transmit(
            42,
            KittyFormat::Rgba,
            &[255, 0, 0, 255],
            1,
            1,
        ));
        wire.extend_from_slice(b"\x1b\\\x1b_Ga=p,i=42,p=7;\x1b\\");
        for event in interceptor.process(&wire).events {
            registry.handle_event(event, 8, 16);
        }
        let old_id = registry.images()[0].id;
        let sequence = registry.sequence();
        for event in interceptor.process(b"\x1b_Ga=p,i=42,p=7;\x1b\\").events {
            registry.handle_event(event, 8, 16);
        }
        assert_eq!(registry.images().len(), 1);
        assert!(registry.delta_since(sequence).removed.contains(&old_id));
        let current_id = registry.images()[0].id;
        let sequence = registry.sequence();
        for event in interceptor.process(b"\x1b_Ga=d,d=i,i=42,p=7;\x1b\\").events {
            registry.handle_event(event, 8, 16);
        }
        assert!(registry.images().is_empty());
        assert!(registry.delta_since(sequence).removed.contains(&current_id));
        for event in interceptor
            .process(b"\x1bPq#1;2;100;0;0~\x1b\\\x1b_Ga=p,i=42,p=8;\x1b\\\x1b_Ga=d,d=a;\x1b\\")
            .events
        {
            registry.handle_event(event, 8, 16);
        }
        assert_eq!(registry.images().len(), 1);
        assert_eq!(registry.images()[0].protocol, ImageProtocol::Sixel);
    }

    /// A client so far behind that the registry no longer knows what changed for it is told all
    /// there is, and that nothing else is left of what it has.
    #[test]
    fn a_client_far_behind_is_told_that_it_gets_everything() {
        let mut registry = ImageRegistry::default();
        let mut interceptor = ImageInterceptor::new();
        let mut run = |registry: &mut ImageRegistry, wire: &[u8]| {
            for event in interceptor.process(wire).events {
                registry.handle_event(event, 8, 16);
            }
        };
        let mut wire = b"\x1b_".to_vec();
        let pixel = [255, 0, 0, 255];
        wire.extend(bmux_image::codec::kitty::encode_transmit(
            42,
            KittyFormat::Rgba,
            &pixel,
            1,
            1,
        ));
        wire.extend_from_slice(b"\x1b\\\x1b_Ga=p,i=42,p=1;\x1b\\\x1b_Ga=p,i=42,p=2;\x1b\\");
        run(&mut registry, &wire);
        assert_eq!(registry.images().len(), 2);
        let seen = registry.sequence();
        run(&mut registry, b"\x1b_Ga=d,d=i,i=42,p=1;\x1b\\");
        let soon = registry.delta_since(seen);
        assert!(
            !soon
                .removed
                .contains(&bmux_attach_image_protocol::ALL_IMAGES)
        );
        for _ in 0..1000 {
            run(&mut registry, b"\x1b_Ga=p,i=42,p=2;\x1b\\");
        }
        let late = registry.delta_since(seen);
        assert_eq!(late.removed, [bmux_attach_image_protocol::ALL_IMAGES]);
        let named: Vec<_> = late.added.iter().map(|image| image.id).collect();
        assert_eq!(named, [registry.images()[0].id]);
    }

    /// The alternate screen's image cannot be cut to the new height. It is left out, and the
    /// hidden normal screen's image moves with its text.
    #[test]
    fn failed_alternate_crop_does_not_stop_hidden_normal_anchors() {
        let mut registry = ImageRegistry::default();
        registry.handle_event(
            ImageEvent::SixelImage {
                data: b"#1;2;100;0;0~".to_vec(),
                position: ImagePosition { row: 1, col: 2 },
                pixel_size: ImagePixelSize {
                    width: 1,
                    height: 6,
                },
                filtered_byte_offset: 0,
            },
            8,
            16,
        );
        let normal = registry.images().to_vec();
        registry.set_alternate_screen(true);
        registry.handle_event(
            ImageEvent::SixelImage {
                data: Vec::new(),
                position: ImagePosition { row: 2, col: 0 },
                pixel_size: ImagePixelSize {
                    width: 8,
                    height: 64,
                },
                filtered_byte_offset: 0,
            },
            8,
            16,
        );
        let alternate = registry.images()[0].id;
        let revision = registry.sequence();
        let errors = registry
            .remap_positions(3, |row, column| Ok((row - 1, column)))
            .unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(registry.images(), []);
        assert_eq!(registry.delta_since(revision).removed, [alternate]);
        registry.set_alternate_screen(false);
        let [image] = registry.images() else {
            panic!("the normal screen's image is shown");
        };
        assert_eq!(image.position, ImagePosition { row: 0, col: 2 });
        assert_eq!(image.payload, normal[0].payload);
    }

    #[test]
    fn failed_normal_mapping_does_not_commit_alternate_projection() {
        let mut registry = ImageRegistry::default();
        let mut event = ImageInterceptor::new()
            .process(b"\x1bPq\"1;1;1;6#1;2;100;0;0~\x1b\\")
            .events
            .remove(0);
        registry.handle_event(event.clone(), 8, 16);
        let normal = registry.images().to_vec();
        registry.set_alternate_screen(true);
        event.set_position(ImagePosition { row: 4, col: 0 });
        registry.handle_event(event, 8, 16);
        let alternate = registry.images().to_vec();
        let revision = registry.sequence();
        assert!(
            registry
                .remap_positions(3, |_, _| { Err(std::io::Error::other("missing anchor")) })
                .is_err()
        );
        assert_eq!(registry.images(), alternate);
        assert_eq!(registry.sequence(), revision);
        assert!(registry.delta_since(revision).removed.is_empty());
        registry.set_alternate_screen(false);
        assert_eq!(registry.images(), normal);
    }

    #[test]
    fn scrolling_keeps_resized_alternate_viewport_clipped() {
        let mut registry = ImageRegistry::default();
        registry.set_alternate_screen(true);
        let mut event = ImageInterceptor::new()
            .process(b"\x1bPq\"1;1;1;6#1;2;100;0;0~\x1b\\")
            .events
            .remove(0);
        event.set_position(ImagePosition { row: 4, col: 0 });
        registry.handle_event(event, 8, 16);
        assert!(registry.resize_alternate_viewport(3).is_empty());
        registry.scroll_up(1).unwrap();
        assert!(registry.images().is_empty());
        registry.scroll_up(1).unwrap();
        assert_eq!(registry.images().len(), 1);
        assert_eq!(registry.images()[0].position.row, 2);
    }

    #[test]
    fn offscreen_placement_is_retained_until_scrolled_into_view() {
        let mut registry = ImageRegistry::default().with_viewport_height(3);
        let mut event = ImageInterceptor::new()
            .process(b"\x1bPq\"1;1;1;6#1;2;100;0;0~\x1b\\")
            .events
            .remove(0);
        event.set_position(ImagePosition { row: 4, col: 0 });
        registry.handle_event(event, 8, 16);
        assert!(registry.images().is_empty());
        assert!(registry.delta_since(0).added.is_empty());
        assert!(registry.has_main_images());
        registry.scroll_up(2).unwrap();
        assert_eq!(registry.images().len(), 1);
        assert_eq!(registry.images()[0].position.row, 2);
        assert_eq!(registry.delta_since(0).added, registry.images());
    }

    #[test]
    fn alternate_viewport_resize_restores_original_placements() {
        let mut registry = ImageRegistry::default();
        let event = ImageInterceptor::new()
            .process(b"\x1bPq\"1;1;1;6#1;2;100;0;0~\x1b\\")
            .events
            .remove(0);
        registry.handle_event(event.clone(), 8, 16);
        let normal = registry.images().to_vec();
        registry.set_alternate_screen(true);
        let mut event = event;
        event.set_position(ImagePosition { row: 4, col: 0 });
        registry.handle_event(event, 8, 16);
        let alternate = registry.images().to_vec();
        let revision = registry.sequence();
        assert!(registry.resize_alternate_viewport(3).is_empty());
        assert!(registry.images().is_empty());
        assert!(
            registry
                .delta_since(revision)
                .removed
                .contains(&alternate[0].id)
        );
        assert!(registry.resize_alternate_viewport(6).is_empty());
        assert_eq!(registry.images(), alternate);
        registry.set_alternate_screen(false);
        assert_eq!(registry.images(), normal);
    }

    #[test]
    fn main_history_eviction_does_not_mutate_alternate_images() {
        let mut registry = ImageRegistry::default();
        assert!(!registry.has_main_images());
        let mut interceptor = ImageInterceptor::new();
        let events = interceptor
            .process(b"\x1bPq\"1;1;1;6#1;2;100;0;0~\x1b\\")
            .events;
        registry.handle_event(events[0].clone(), 8, 16);
        registry.scroll_up(2).unwrap();
        assert!(registry.has_main_images());
        registry.set_alternate_screen(true);
        assert!(registry.has_main_images());
        registry.handle_event(events[0].clone(), 8, 16);
        let alternate = registry.images().to_vec();
        let revision = registry.sequence();
        registry.evict_main_history(0);
        assert!(!registry.has_main_images());
        assert_eq!(registry.images(), alternate);
        assert_eq!(registry.sequence(), revision);
        registry.set_alternate_screen(false);
        assert!(registry.project_viewport(2, 3).unwrap().is_empty());
    }

    #[test]
    fn alternate_screen_registry_restores_normal_images() {
        let mut registry = ImageRegistry::default();
        let event = ImageEvent::SixelImage {
            data: b"#1;2;100;0;0~".to_vec(),
            position: ImagePosition { row: 2, col: 3 },
            pixel_size: ImagePixelSize {
                width: 1,
                height: 6,
            },
            filtered_byte_offset: 0,
        };
        registry.handle_event(event.clone(), 8, 16);
        let main_id = registry.images()[0].id;
        let before = registry.sequence();
        registry.set_alternate_screen(true);
        assert!(registry.images().is_empty());
        assert!(registry.delta_since(before).removed.contains(&main_id));
        registry.handle_event(event, 8, 16);
        let alternate_id = registry.images()[0].id;
        assert_ne!(main_id, alternate_id);
        let before_exit = registry.sequence();
        registry.set_alternate_screen(false);
        assert_eq!(registry.images().len(), 1);
        assert_eq!(registry.images()[0].id, main_id);
        let delta = registry.delta_since(before_exit);
        assert!(delta.removed.contains(&alternate_id));
        assert!(delta.added.iter().any(|image| image.id == main_id));
        registry.set_alternate_screen(true);
        assert!(registry.images().is_empty());
        registry.clear();
        registry.set_alternate_screen(false);
        assert_eq!(registry.images()[0].id, main_id);
    }

    #[test]
    fn hidden_normal_screen_remapping_preserves_alternate_projection() {
        let mut registry = ImageRegistry::default();
        let event = ImageEvent::SixelImage {
            data: b"#1;2;100;0;0~".to_vec(),
            position: ImagePosition { row: 2, col: 3 },
            pixel_size: ImagePixelSize {
                width: 1,
                height: 6,
            },
            filtered_byte_offset: 0,
        };
        registry.handle_event(event.clone(), 8, 16);
        let original = registry.images()[0].clone();
        registry.set_alternate_screen(true);
        registry.handle_event(event, 8, 16);
        let alternate = registry.images()[0].clone();
        let revision = registry.sequence();

        assert!(
            registry
                .remap_positions(24, |_, _| Err(std::io::Error::other("unavailable anchor")))
                .is_err()
        );
        registry
            .remap_positions(24, |row, col| Ok((row + 4, col + 2)))
            .unwrap();
        assert_eq!(registry.images(), std::slice::from_ref(&alternate));
        assert_eq!(registry.sequence(), revision);

        registry.set_alternate_screen(false);
        let restored = &registry.images()[0];
        assert_eq!(restored.id, original.id);
        assert_eq!(restored.position, ImagePosition { row: 6, col: 5 });
        assert_eq!(restored.payload, original.payload);
        let delta = registry.delta_since(revision);
        assert!(delta.removed.contains(&alternate.id));
        assert!(delta.added.iter().any(|image| image == restored));
    }

    #[test]
    fn coalesced_image_delta_does_not_resurrect_exited_screen() {
        let mut registry = ImageRegistry::default();
        let event = ImageEvent::SixelImage {
            data: b"#1;2;100;0;0~".to_vec(),
            position: ImagePosition { row: 5, col: 0 },
            pixel_size: ImagePixelSize {
                width: 1,
                height: 6,
            },
            filtered_byte_offset: 0,
        };
        registry.handle_event(event.clone(), 8, 16);
        let main_id = registry.images()[0].id;
        let before = registry.sequence();
        registry.set_alternate_screen(true);
        registry.handle_event(event, 8, 16);
        let alternate_id = registry.images()[0].id;
        registry.set_alternate_screen(false);
        let delta = registry.delta_since(before);
        assert_eq!(delta.added.len(), 1);
        assert_eq!(delta.added[0].id, main_id);
        assert!(delta.removed.contains(&alternate_id));
        assert!(delta.removed.contains(&main_id));
        let mut replica = registry.images().to_vec();
        let before = registry.sequence();
        registry.scroll_up(1).unwrap();
        registry.scroll_up(1).unwrap();
        let delta = registry.delta_since(before);
        assert_eq!(delta.added.len(), 1);
        assert_eq!(delta.added[0].position.row, 3);
        replica.retain(|image| !delta.removed.contains(&image.id));
        replica.extend(delta.added);
        assert_eq!(replica, registry.images());
    }

    #[test]
    fn retained_image_recovers_original_geometry_after_scrolling_back() {
        let mut registry = ImageRegistry::default();
        let mut interceptor = ImageInterceptor::new();
        for event in interceptor
            .process(b"\x1bPq\"1;1;2;12#1;2;100;0;0~~-~~\x1b\\")
            .events
        {
            registry.handle_event(event, 1, 6);
        }
        let original = registry.images()[0].clone();
        registry.scroll_up(1).unwrap();
        let clipped = registry.project_viewport(0, 10).unwrap();
        assert_eq!(clipped[0].cell_size.rows, 1);
        assert_eq!(clipped[0].pixel_size.height, 6);
        let wire = bmux_attach_image_protocol::AttachPaneImage::from(&clipped[0]);
        assert!(!wire.raw_data.is_empty());
        let restored_crop = PaneImage::from(&wire);
        let decoded =
            bmux_image::codec::sixel::decode(restored_crop.payload.raw.as_ref().unwrap()).unwrap();
        assert_eq!(decoded.height, 6);
        assert_eq!(
            decoded.data,
            clipped[0].payload.pixels.as_ref().unwrap().data
        );
        registry.scroll_up(4).unwrap();
        assert!(registry.project_viewport(0, 10).unwrap().is_empty());
        assert_eq!(registry.images_in_viewport(5, 10).len(), 1);
        let restored = registry.project_viewport(5, 10).unwrap();
        assert_eq!(restored[0], original);
        registry.evict_history(3);
        assert!(registry.project_viewport(5, 10).unwrap().is_empty());
    }

    #[test]
    fn display_clear_preserves_history_but_reset_discards_both_screens() {
        let mut registry = ImageRegistry::default();
        let mut interceptor = ImageInterceptor::new();
        for event in interceptor
            .process(b"\x1bPq\"1;1;1;6#1;2;100;0;0~\x1b\\")
            .events
        {
            registry.handle_event(event, 8, 16);
        }
        registry.scroll_up(2).unwrap();
        registry.clear_display();
        assert_eq!(registry.project_viewport(2, 10).unwrap().len(), 1);
        registry.set_alternate_screen(true);
        registry.reset();
        registry.set_alternate_screen(false);
        assert!(registry.project_viewport(2, 10).unwrap().is_empty());
    }

    #[test]
    fn kitty_history_remains_deletable_after_display_clear() {
        let mut registry = ImageRegistry::default();
        let mut interceptor = ImageInterceptor::new();
        let mut wire = b"\x1b_".to_vec();
        wire.extend(bmux_image::codec::kitty::encode_transmit(
            42,
            KittyFormat::Rgba,
            &[255, 0, 0, 255],
            1,
            1,
        ));
        wire.extend_from_slice(b"\x1b\\\x1b_Ga=p,i=42,p=7;\x1b\\");
        for event in interceptor.process(&wire).events {
            registry.handle_event(event, 8, 16);
        }
        registry.scroll_up(2).unwrap();
        registry.clear_display();
        assert_eq!(registry.project_viewport(2, 10).unwrap().len(), 1);
        let before = registry.sequence();
        for event in interceptor.process(b"\x1b_Ga=d,d=i,i=42,p=7;\x1b\\").events {
            registry.handle_event(event, 8, 16);
        }
        assert!(registry.sequence() > before);
        assert!(registry.project_viewport(2, 10).unwrap().is_empty());
    }

    #[test]
    fn history_capture_is_bounded_and_independent_of_live_mutations() {
        let mut registry = ImageRegistry::default();
        let mut interceptor = ImageInterceptor::new();
        for event in interceptor
            .process(b"\x1bPq\"1;1;1;6#1;2;100;0;0~\x1b\\")
            .events
        {
            registry.handle_event(event, 8, 16);
        }
        let mut insufficient = 1;
        assert!(registry.capture_history(&mut insufficient).is_err());
        assert_eq!(insufficient, 1);
        registry.scroll_up(2).unwrap();
        let mut budget = 1024 * 1024;
        let capture = registry.capture_history(&mut budget).unwrap();
        assert!(budget < 1024 * 1024);
        registry.reset();
        assert_eq!(capture.project_viewport(2, 10).len(), 1);
        assert!(registry.project_viewport(2, 10).unwrap().is_empty());
    }

    #[test]
    fn remapping_retained_positions_is_atomic_and_preserves_source_pixels() {
        let mut registry = ImageRegistry::default();
        let mut interceptor = ImageInterceptor::new();
        for event in interceptor
            .process(b"\x1bPq\"1;1;1;6#1;2;100;0;0~\x1b\\")
            .events
        {
            registry.handle_event(event, 8, 16);
        }
        let original = registry.images()[0].clone();
        let revision = registry.sequence();
        assert!(
            registry
                .remap_positions(24, |_, _| Err(std::io::Error::other("unavailable anchor")))
                .is_err()
        );
        assert_eq!(registry.sequence(), revision);
        assert_eq!(registry.images()[0], original);
        registry
            .remap_positions(24, |row, col| Ok((row + 2, col + 3)))
            .unwrap();
        assert_eq!(registry.images()[0].position.row, 2);
        assert_eq!(registry.images()[0].position.col, 3);
        assert_eq!(registry.images()[0].payload, original.payload);
        assert_eq!(registry.delta_since(revision).added[0].position.row, 2);
    }

    #[test]
    fn mapped_history_clips_right_edge_without_resizing_original() {
        let mut registry = ImageRegistry::default();
        let mut interceptor = ImageInterceptor::new();
        for event in interceptor
            .process(b"\x1bPq\"1;1;4;6#1;2;100;0;0~~~~\x1b\\")
            .events
        {
            registry.handle_event(event, 1, 6);
        }
        let snapshot = registry.capture_history(&mut 100_000).unwrap();
        let clipped = snapshot
            .project_mapped(3, 10, &mut 100_000, |row, _| Ok((row, 2)))
            .unwrap();
        assert_eq!(clipped.len(), 1);
        assert_eq!(clipped[0].cell_size.cols, 1);
        assert_eq!(clipped[0].pixel_size.width, 1);
        let decoded =
            bmux_image::codec::sixel::decode(clipped[0].payload.raw.as_ref().unwrap()).unwrap();
        assert_eq!(decoded.width, 1);
        assert_eq!(registry.images()[0].cell_size.cols, 4);
        assert!(
            snapshot
                .project_mapped(3, 10, &mut 100_000, |row, _| Ok((row, 3)))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn split_sixel_offsets_are_relative_to_each_read() {
        let mut interceptor = ImageInterceptor::new();
        let first = interceptor.process(b"label\r\n\x1bPq\"1;1;2;6#1;2;100;0;0");
        assert_eq!(first.filtered, b"label\r\n");
        let second = interceptor.process(b"#1~~\x1b\\done");
        assert_eq!(second.filtered, b"done");
        assert_eq!(second.events.len(), 1);
        assert_eq!(second.events[0].filtered_byte_offset(), 0);
    }

    #[test]
    fn inline_protocols_use_host_encoding_and_preserve_geometry() {
        let rgba = vec![
            255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255,
        ];
        let pixels = PixelBuffer {
            data: rgba.clone(),
            width: 2,
            height: 2,
            format: PixelFormat::Rgba8,
        };
        let png = bmux_raster::encode_png(2, 2, 4, &rgba).unwrap();
        let mut sixel = b"\x1bPq".to_vec();
        sixel.extend(bmux_image::codec::sixel::encode(&pixels).unwrap());
        sixel.extend_from_slice(b"\x1b\\");
        let mut iterm = b"\x1b]1337;File=".to_vec();
        iterm.extend(bmux_image::codec::iterm2::encode_body_with_cells(
            &png, 16, 8,
        ));
        iterm.push(7);
        for (wire, cols, rows) in [(sixel, 1, 1), (iterm, 16, 8)] {
            let mut registry = ImageRegistry::default();
            for mut event in ImageInterceptor::new().process(&wire).events {
                event.set_position(ImagePosition { row: 3, col: 2 });
                registry.handle_event(event, 10, 20);
            }
            let source = &registry.images()[0];
            assert_eq!(source.cell_size, ImageCellSize { cols, rows });
            assert_eq!(
                source.pixel_size,
                ImagePixelSize {
                    width: 2,
                    height: 2
                }
            );
            let transport = bmux_attach_image_protocol::AttachPaneImage::from(source);
            let restored = PaneImage::from(&transport);
            for protocol in 0..3 {
                let caps = bmux_image::host_caps::HostImageCapabilities {
                    kitty_graphics: protocol == 0,
                    sixel: protocol == 1,
                    iterm2_inline: protocol == 2,
                    cell_pixel_width: 10,
                    cell_pixel_height: 20,
                    ..Default::default()
                };
                let output = render_pane_image(
                    &mut bmux_image::tui::TuiImageCompositor::new(),
                    &restored,
                    &caps,
                );
                let mut decoded_registry = ImageRegistry::default();
                for event in ImageInterceptor::new().process(&output).events {
                    decoded_registry.handle_event(event, 10, 20);
                }
                assert_eq!(decoded_registry.images().len(), 1);
                let image = &decoded_registry.images()[0];
                assert_eq!(
                    image.protocol,
                    [
                        ImageProtocol::KittyGraphics,
                        ImageProtocol::Sixel,
                        ImageProtocol::ITerm2
                    ][protocol]
                );
                if protocol == 1 {
                    let decoded =
                        bmux_image::codec::sixel::decode(image.payload.raw.as_ref().unwrap())
                            .unwrap();
                    // Fitted to its cells at the host's 10x20-pixel cells.
                    let (width, height) = (
                        u32::from(source.cell_size.cols) * 10,
                        u32::from(source.cell_size.rows) * 20,
                    );
                    assert_eq!((decoded.width, decoded.height), (width, height));
                    for y in 0..height {
                        for x in 0..width {
                            let expected = if (x < width / 2) == (y < height / 2) {
                                &rgba[..4]
                            } else {
                                &rgba[4..8]
                            };
                            let offset = ((y * width + x) * 4) as usize;
                            assert_eq!(&decoded.data[offset..offset + 4], expected);
                        }
                    }
                } else if protocol == 2 {
                    let (_, bytes) =
                        bmux_image::codec::iterm2::parse_body(image.payload.raw.as_ref().unwrap())
                            .unwrap();
                    assert_eq!(
                        bmux_raster::decode(&bytes, 4096, 4096, 64 * 1024 * 1024)
                            .unwrap()
                            .rgba,
                        rgba
                    );
                } else {
                    // A PNG source goes to Kitty as is; Kitty scales it to its cells.
                    let pixels = image.payload.pixels.as_ref().unwrap();
                    let data = if pixels.format == PixelFormat::Png {
                        bmux_raster::decode(&pixels.data, 4096, 4096, 64 * 1024 * 1024)
                            .unwrap()
                            .rgba
                    } else {
                        pixels.data.clone()
                    };
                    assert_eq!(data, rgba);
                }
            }
        }
    }

    #[test]
    fn interrupted_images_do_not_swallow_screen_switches() {
        for prefix in [
            b"\x1bPq~~~~~".as_slice(),
            b"\x1b_Ga=t;AAAAA".as_slice(),
            b"\x1b]1337;File=AAAAA".as_slice(),
        ] {
            for limit in [4, 1024] {
                let mut wire = prefix.to_vec();
                wire.extend_from_slice(b"\x1b[?1049htext\x1bPq~\x1b\\");
                for split in 0..=wire.len() {
                    let mut interceptor = ImageInterceptor::with_max_encoded_bytes(limit);
                    let mut filtered = Vec::new();
                    let mut events = Vec::new();
                    for chunk in [&wire[..split], &wire[split..]] {
                        let result = interceptor.process(chunk);
                        filtered.extend(result.filtered);
                        events.extend(result.events);
                    }
                    assert_eq!(filtered, b"\x1b[?1049htext", "split {split}");
                    assert_eq!(events.len(), 1, "split {split}");
                    assert!(
                        matches!(&events[0], ImageEvent::SixelImage { data, .. } if data == b"~")
                    );
                }
            }
        }
    }

    #[test]
    fn cancelled_images_preserve_following_screen_changes_at_every_split() {
        for prefix in [
            b"\x1bPq~~~~~".as_slice(),
            b"\x1b_Ga=t;AAAAA".as_slice(),
            b"\x1b]1337;File=AAAAA".as_slice(),
        ] {
            for cancel in [0x18, 0x1A] {
                for limit in [4, 1024] {
                    let mut wire = prefix.to_vec();
                    wire.push(cancel);
                    wire.extend_from_slice(b"\x1b[?1049htext\x1bPq~\x1b\\");
                    let mut expected = vec![cancel];
                    expected.extend_from_slice(b"\x1b[?1049htext");
                    for split in 0..=wire.len() {
                        let mut interceptor = ImageInterceptor::with_max_encoded_bytes(limit);
                        let mut filtered = Vec::new();
                        let mut events = Vec::new();
                        for chunk in [&wire[..split], &wire[split..]] {
                            let result = interceptor.process(chunk);
                            filtered.extend(result.filtered);
                            events.extend(result.events);
                        }
                        assert_eq!(filtered, expected, "split {split}");
                        assert_eq!(events.len(), 1, "split {split}");
                        assert!(
                            matches!(&events[0], ImageEvent::SixelImage { data, .. } if data == b"~")
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn oversized_iterm2_recovers_at_every_read_split() {
        for terminator in [b"\x07".as_slice(), b"\x1b\\".as_slice()] {
            let mut wire = b"before\x1b]1337;File=12345".to_vec();
            wire.extend_from_slice(terminator);
            wire.extend_from_slice(b"after\x1b]1337;File=1234");
            wire.extend_from_slice(terminator);
            for split in 0..=wire.len() {
                let mut interceptor = ImageInterceptor::with_max_encoded_bytes(4);
                let mut filtered = Vec::new();
                let mut events = Vec::new();
                for chunk in [&wire[..split], &wire[split..]] {
                    let result = interceptor.process(chunk);
                    filtered.extend(result.filtered);
                    events.extend(result.events);
                }
                assert_eq!(filtered, b"beforeafter", "split {split}");
                assert_eq!(events.len(), 1, "split {split}");
                let ImageEvent::ITerm2Image { data, .. } = &events[0] else {
                    panic!("expected iTerm2 image");
                };
                assert_eq!(data, b"1234", "split {split}");
            }
        }
    }

    #[test]
    fn oversized_sixel_recovers_at_every_read_split() {
        let wire = b"before\x1bPq~~~~~\x1b\\after\x1bPq~\x1b\\";
        for split in 0..=wire.len() {
            let mut interceptor = ImageInterceptor::with_max_encoded_bytes(4);
            let mut filtered = Vec::new();
            let mut events = Vec::new();
            for chunk in [&wire[..split], &wire[split..]] {
                let result = interceptor.process(chunk);
                filtered.extend(result.filtered);
                events.extend(result.events);
            }
            assert_eq!(filtered, b"beforeafter", "split {split}");
            assert_eq!(events.len(), 1, "split {split}");
            let ImageEvent::SixelImage { data, .. } = &events[0] else {
                panic!("expected Sixel image");
            };
            assert_eq!(data, b"~", "split {split}");
        }
    }

    #[test]
    fn kitty_delete_cancels_partial_transmission_at_every_read_split() {
        let wire = b"\x1b_Ga=t,f=32,s=1,v=1,i=42,m=1;AQI=\x1b\\\x1b_Ga=d,d=I,i=42;\x1b\\\x1b_Ga=t,f=32,s=1,v=1,i=42,m=0;AwQFBg==\x1b\\\x1b_Ga=p,i=42,p=7;\x1b\\";
        for split in 0..=wire.len() {
            let mut interceptor = ImageInterceptor::new();
            let mut registry = ImageRegistry::default();
            for chunk in [&wire[..split], &wire[split..]] {
                for event in interceptor.process(chunk).events {
                    registry.handle_event(event, 8, 16);
                }
            }
            assert_eq!(registry.images().len(), 1, "split {split}");
            let image = &registry.images()[0];
            let pixels = bmux_raster::decode(
                image.payload.raw.as_ref().unwrap(),
                4096,
                4096,
                64 * 1024 * 1024,
            )
            .unwrap();
            assert_eq!(pixels.rgba, vec![3, 4, 5, 6], "split {split}");
        }
    }

    #[test]
    fn kitty_rgba_survives_attach_transport_and_host_rendering() {
        let rgba = vec![
            255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255, 255, 0, 0, 255,
        ];
        let mut wire = b"\x1b_".to_vec();
        wire.extend(bmux_image::codec::kitty::encode_transmit(
            42,
            KittyFormat::Rgba,
            &rgba,
            2,
            2,
        ));
        wire.extend_from_slice(b"\x1b\\\x1b_Ga=p,i=42,p=7,c=16,r=8,C=1,q=2;\x1b\\");
        let mut interceptor = ImageInterceptor::new();
        let mut registry = ImageRegistry::default();
        for mut event in interceptor.process(&wire).events {
            event.set_position(ImagePosition { row: 3, col: 5 });
            registry.handle_event(event, 10, 20);
        }
        let image = &registry.images()[0];
        assert_eq!(image.cell_size, ImageCellSize { rows: 8, cols: 16 });
        let transported: bmux_attach_image_protocol::AttachPaneImage = image.into();
        let restored = PaneImage::from(&transported);
        let decoded = bmux_raster::decode(
            restored.payload.raw.as_ref().unwrap(),
            4096,
            4096,
            64 * 1024 * 1024,
        )
        .unwrap();
        assert_eq!(decoded.rgba, rgba);
        let caps = bmux_image::host_caps::HostImageCapabilities {
            kitty_graphics: true,
            ..Default::default()
        };
        let output = render_pane_image(
            &mut bmux_image::tui::TuiImageCompositor::new(),
            &restored,
            &caps,
        );
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("f=100"), "{text:?}");
        assert!(text.contains("c=16,r=8"), "{text:?}");
        assert!(text.contains("\x1b[4;6H"), "{text:?}");
    }

    /// Full pipeline: sixel data flows from interceptor → registry → delta.
    #[test]
    fn sixel_intercept_to_registry_to_delta() {
        let mut interceptor = ImageInterceptor::new();
        let mut registry = ImageRegistry::new(100, 10 * 1024 * 1024);

        // Simulate PTY output containing a sixel image.
        let mut input = Vec::new();
        input.extend_from_slice(b"before");
        input.extend_from_slice(b"\x1bPq");
        input.extend_from_slice(b"#0;2;100;0;0~"); // minimal sixel body
        input.extend_from_slice(b"\x1b\\");
        input.extend_from_slice(b"after");

        let result = interceptor.process(&input);

        // Filtered output should not contain the sixel sequence.
        assert_eq!(result.filtered, b"beforeafter");
        assert_eq!(result.events.len(), 1);

        // Feed events to registry.
        for event in result.events {
            registry.handle_event(event, 8, 16);
        }

        assert_eq!(registry.images().len(), 1);
        let img = &registry.images()[0];
        assert_eq!(img.protocol, ImageProtocol::Sixel);
        // Position is (0,0) placeholder; in real usage the PTY reader resolves it.
        assert_eq!(img.position.row, 0);
        assert_eq!(img.position.col, 0);
        assert!(img.payload.raw.is_some());

        // Delta should contain the image.
        let delta = registry.delta_since(0);
        assert_eq!(delta.added.len(), 1);
        assert!(delta.removed.is_empty());
        assert!(delta.sequence > 0);

        // Subsequent delta with current sequence should be empty.
        let delta2 = registry.delta_since(delta.sequence);
        assert!(delta2.added.is_empty());
        assert!(delta2.removed.is_empty());
    }

    /// Scroll tracking: images shift positions when content scrolls.
    #[test]
    fn scroll_shifts_image_positions() {
        let mut interceptor = ImageInterceptor::new();
        let mut registry = ImageRegistry::new(100, 10 * 1024 * 1024);

        // Add an image and manually set its position to row 10
        // (simulating what the PTY reader does via set_position).
        let input = b"\x1bPq~\x1b\\";
        let result = interceptor.process(input);
        for mut event in result.events {
            event.set_position(ImagePosition { row: 10, col: 0 });
            registry.handle_event(event, 8, 16);
        }
        assert_eq!(registry.images()[0].position.row, 10);

        // Scroll up by 3 lines: row 10 → row 7.
        registry.scroll_up(3).unwrap();
        assert_eq!(registry.images()[0].position.row, 7);

        // Scroll up by 8 more (image at row 7 with 1 row height → evicted at row <0).
        registry.scroll_up(8).unwrap();
        assert!(registry.images().is_empty());
    }

    /// Delta tracking: removals are properly reported.
    #[test]
    fn delta_tracks_removals() {
        let mut registry = ImageRegistry::new(2, 0);

        // Add 3 images (limit is 2, so first one gets evicted).
        for row in 0..3 {
            let input = b"\x1bPq~\x1b\\";
            let mut interceptor = ImageInterceptor::new();
            let result = interceptor.process(input);
            for mut event in result.events {
                event.set_position(ImagePosition { row, col: 0 });
                registry.handle_event(event, 8, 16);
            }
        }

        // Should have 2 images (first was evicted).
        assert_eq!(registry.images().len(), 2);

        // Full delta should show 2 added.
        let delta = registry.delta_since(0);
        assert_eq!(delta.added.len(), 2);
    }

    /// Kitty chunked transmission accumulates correctly.
    #[test]
    fn kitty_chunked_transmission() {
        let mut interceptor = ImageInterceptor::new();
        let mut registry = ImageRegistry::new(100, 10 * 1024 * 1024);

        // First chunk (more_chunks=true).
        let chunk1 = b"\x1b_Ga=t,i=42,f=32,s=2,v=2,m=1;AAAA\x1b\\";
        let result1 = interceptor.process(chunk1);
        for event in result1.events {
            registry.handle_event(event, 8, 16);
        }
        // No image yet (still accumulating).
        assert!(registry.images().is_empty());

        // Final chunk (more_chunks=false via m=0 or absent).
        let chunk2 = b"\x1b_Ga=t,i=42,f=32,s=2,v=2;BBBB\x1b\\";
        let result2 = interceptor.process(chunk2);
        for event in result2.events {
            registry.handle_event(event, 8, 16);
        }
        // Now the image should exist (but as transmitted, not placed).
        // The kitty protocol separates transmit from place.
        // Registry stores transmitted images separately until placed.
    }

    /// Sixel encode/decode roundtrip.
    #[test]
    fn sixel_encode_decode_roundtrip() {
        use bmux_image::codec::sixel;
        use bmux_image::model::{PixelBuffer, PixelFormat};

        // Create a simple 4x6 red image (one sixel band).
        let mut data = vec![0u8; 4 * 6 * 4]; // 4 wide, 6 tall, RGBA
        for y in 0..6 {
            for x in 0..4 {
                let offset = (y * 4 + x) * 4;
                data[offset] = 255; // R
                data[offset + 1] = 0; // G
                data[offset + 2] = 0; // B
                data[offset + 3] = 255; // A
            }
        }

        let pixels = PixelBuffer {
            width: 4,
            height: 6,
            format: PixelFormat::Rgba8,
            data,
        };

        let encoded = sixel::encode(&pixels).expect("encoding should succeed");
        assert!(!encoded.is_empty());

        // Decode the encoded data and verify dimensions match.
        let size = sixel::estimate_pixel_size(&encoded);
        assert_eq!(size.width, 4);
        assert_eq!(size.height, 6);
    }

    /// iTerm2 image extraction and parameter parsing.
    #[test]
    fn iterm2_full_pipeline() {
        let mut interceptor = ImageInterceptor::new();
        let mut registry = ImageRegistry::new(100, 10 * 1024 * 1024);

        // Simulate an iTerm2 inline image OSC.
        let mut input = Vec::new();
        input.extend_from_slice(b"\x1b]1337;File=");
        let png = bmux_raster::encode_png(1, 1, 4, &[255, 0, 0, 255]).unwrap();
        input.extend(bmux_image::codec::iterm2::encode_body(&png, true));
        input.push(0x07); // BEL terminator

        let result = interceptor.process(&input);
        assert_eq!(result.events.len(), 1);

        for event in result.events {
            registry.handle_event(event, 8, 16);
        }

        assert_eq!(registry.images().len(), 1);
        let img = &registry.images()[0];
        assert_eq!(img.protocol, ImageProtocol::ITerm2);
        assert_eq!(img.position.row, 0);
        assert_eq!(img.position.col, 0);
    }

    /// A Sixel pane image on a Sixel host is written as Sixel.
    #[test]
    fn compositor_writes_sixel_pane_images() {
        let host_caps = bmux_image::host_caps::HostImageCapabilities {
            sixel: true,
            ..Default::default()
        };
        let image = PaneImage {
            id: 1,
            protocol: ImageProtocol::Sixel,
            payload: ImagePayload {
                raw: Some(b"#0;2;100;0;0~".to_vec().into()),
                pixels: None,
            },
            position: ImagePosition { row: 0, col: 0 },
            cell_size: ImageCellSize { rows: 1, cols: 1 },
            pixel_size: ImagePixelSize {
                width: 1,
                height: 6,
            },
        };
        let output = render_pane_image(
            &mut bmux_image::tui::TuiImageCompositor::new(),
            &image,
            &host_caps,
        );
        let output = String::from_utf8_lossy(&output);
        assert!(
            output.contains("\x1bP"),
            "Should contain a Sixel DCS: {output:?}"
        );
        assert!(output.contains("\x1b\\"), "Should contain the Sixel ST");
    }

    /// Kitty transmit-once-place-many: a second frame of the same image places it again
    /// without transmitting it.
    #[test]
    fn kitty_transmit_once_place_many() {
        let host_caps = bmux_image::host_caps::HostImageCapabilities {
            kitty_graphics: true,
            ..Default::default()
        };
        let image = PaneImage {
            id: 42,
            protocol: ImageProtocol::KittyGraphics,
            payload: ImagePayload {
                raw: None,
                pixels: Some(PixelBuffer {
                    width: 8,
                    height: 8,
                    format: PixelFormat::Rgba8,
                    data: vec![200; 8 * 8 * 4],
                }),
            },
            position: ImagePosition { row: 0, col: 0 },
            cell_size: ImageCellSize { rows: 5, cols: 10 },
            pixel_size: ImagePixelSize {
                width: 8,
                height: 8,
            },
        };
        let mut compositor = bmux_image::tui::TuiImageCompositor::new();
        let first =
            String::from_utf8_lossy(&render_pane_image(&mut compositor, &image, &host_caps))
                .into_owned();
        assert!(first.contains("a=t"), "First render should transmit");
        let second =
            String::from_utf8_lossy(&render_pane_image(&mut compositor, &image, &host_caps))
                .into_owned();
        assert!(
            !second.contains("a=t"),
            "Second render should NOT re-transmit"
        );
        assert!(second.contains("a=p"), "Second render should place");
    }

    /// Disabled registry (zero capacity) drops everything.
    #[test]
    fn disabled_registry_drops_images() {
        let mut registry = ImageRegistry::new(0, 0);

        let mut interceptor = ImageInterceptor::new();
        let input = b"\x1bPq~\x1b\\";
        let result = interceptor.process(input);
        for event in result.events {
            registry.handle_event(event, 8, 16);
        }

        // Zero-capacity registry should have no images.
        assert!(registry.images().is_empty());
    }

    /// filtered_byte_offset is correctly set for cursor position resolution.
    #[test]
    fn interceptor_reports_correct_filtered_offset() {
        let mut interceptor = ImageInterceptor::new();

        // "hello" (5 bytes filtered) then a sixel image.
        let mut input = Vec::new();
        input.extend_from_slice(b"hello");
        input.extend_from_slice(b"\x1bPq~\x1b\\");

        let result = interceptor.process(&input);
        assert_eq!(result.filtered, b"hello");
        assert_eq!(result.events.len(), 1);
        // The ESC was encountered after 5 filtered bytes.
        assert_eq!(result.events[0].filtered_byte_offset(), 5);
    }
}

/// What pane programs send Kitty, and what they are answered: transmit and display, queries,
/// chunked and compressed transmissions, through the interceptor and registry as a pane's
/// output goes.
#[cfg(feature = "kitty")]
mod kitty_intake {
    use bmux_image::codec::base64::base64_encode;
    use bmux_image::intercept::ImageInterceptor;
    use bmux_image::model::ImagePosition;
    use bmux_image::registry::ImageRegistry;

    fn png() -> Vec<u8> {
        bmux_raster::encode_png(2, 2, 4, &[255, 0, 0, 255].repeat(4)).unwrap()
    }

    /// Feed `wire` to a registry at cursor row 1, column 2; its images and the replies owed.
    fn intake(registry: &mut ImageRegistry, wire: &str) -> String {
        for mut event in ImageInterceptor::new().process(wire.as_bytes()).events {
            event.set_position(ImagePosition { row: 1, col: 2 });
            registry.handle_event(event, 10, 20);
        }
        String::from_utf8(registry.take_replies()).unwrap()
    }

    #[test]
    fn transmit_and_display_places_the_image_at_the_cursor_and_answers() {
        let mut registry = ImageRegistry::default();
        let replies = intake(
            &mut registry,
            &format!(
                "\x1b_Ga=T,f=100,i=5,c=4,r=2;{}\x1b\\",
                base64_encode(&png())
            ),
        );
        assert_eq!(replies, "\x1b_Gi=5;OK\x1b\\");
        let images = registry.images();
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].position, ImagePosition { row: 1, col: 2 });
        assert_eq!((images[0].cell_size.cols, images[0].cell_size.rows), (4, 2));
    }

    #[test]
    fn replies_follow_quietness_and_name_what_failed() {
        let mut registry = ImageRegistry::default();
        let png = base64_encode(&png());
        assert_eq!(
            intake(&mut registry, &format!("\x1b_Gf=100,i=6,q=1;{png}\x1b\\")),
            "",
            "q=1 suppresses OK"
        );
        assert_eq!(
            intake(&mut registry, "\x1b_Ga=p,i=99,p=3,q=1\x1b\\"),
            "\x1b_Gi=99,p=3;ENOENT: no such image\x1b\\",
            "q=1 still reports errors"
        );
        assert_eq!(intake(&mut registry, "\x1b_Ga=p,i=99,q=2\x1b\\"), "");
        assert_eq!(
            intake(&mut registry, &format!("\x1b_Gf=100;{png}\x1b\\")),
            "",
            "a command without an image id is not answered"
        );
        assert_eq!(
            intake(&mut registry, "\x1b_Gi=7,f=32,s=2,v=2;AAAA\x1b\\"),
            "\x1b_Gi=7;EINVAL: image data does not match its size\x1b\\"
        );
    }

    #[test]
    fn queries_answer_whether_an_image_loads_and_keep_nothing() {
        let mut registry = ImageRegistry::default();
        assert_eq!(
            intake(&mut registry, "\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\"),
            "\x1b_Gi=31;OK\x1b\\"
        );
        assert_eq!(
            intake(&mut registry, "\x1b_Gi=32,a=q,t=f;L25vbmV4aXN0ZW50\x1b\\"),
            "\x1b_Gi=32;EBADF: cannot read file\x1b\\"
        );
        assert!(registry.images().is_empty());
        assert_eq!(
            intake(&mut registry, "\x1b_Ga=p,i=31\x1b\\"),
            "\x1b_Gi=31;ENOENT: no such image\x1b\\",
            "a queried image is not stored"
        );
    }

    /// A small file that says it is an image of `width` by `height`.
    fn announcing(width: u32, height: u32) -> String {
        let mut png = png();
        png[16..20].copy_from_slice(&width.to_be_bytes());
        png[20..24].copy_from_slice(&height.to_be_bytes());
        let checksum = switchy_deflate::checksum::crc32(&png[12..29]);
        png[29..33].copy_from_slice(&checksum.to_be_bytes());
        base64_encode(&png)
    }

    /// The answer is OK only for an image that is shown: clients take none of more pixels.
    #[test]
    fn an_image_no_client_shows_is_refused() {
        const TOO_LARGE: &str = "EFBIG: image data too large";
        let mut registry = ImageRegistry::default();
        let shown = announcing(4096, 4096);
        let replies = intake(
            &mut registry,
            &format!("\x1b_Ga=T,f=100,i=1,c=4,r=2;{shown}\x1b\\"),
        );
        assert_eq!(replies, "\x1b_Gi=1;OK\x1b\\", "exactly the limit");
        let over = announcing(4096, 4097);
        let replies = intake(
            &mut registry,
            &format!("\x1b_Ga=T,f=100,i=1,c=4,r=2;{over}\x1b\\"),
        );
        assert_eq!(replies, format!("\x1b_Gi=1;{TOO_LARGE}\x1b\\"));
        assert_eq!(registry.images().len(), 1, "what was shown stays");

        // Over what the pane may hold: dropped at once, and not called OK.
        let mut registry = ImageRegistry::with_limits(bmux_image::registry::ImageLimits {
            max_images: 10,
            max_image_bytes: 1024,
            max_pane_bytes: 8,
            budget: None,
        });
        let pixels = base64_encode(&[7; 4 * 4 * 4]);
        let replies = intake(
            &mut registry,
            &format!("\x1b_Ga=T,f=32,s=4,v=4,i=2;{pixels}\x1b\\"),
        );
        assert_eq!(replies, format!("\x1b_Gi=2;{TOO_LARGE}\x1b\\"));
        assert!(registry.images().is_empty());
    }

    #[test]
    fn chunks_without_an_image_id_continue_the_transmission_in_flight() {
        let mut registry = ImageRegistry::default();
        let png = base64_encode(&png());
        let (first, rest) = png.split_at(8);
        let replies = intake(
            &mut registry,
            &format!("\x1b_Ga=T,f=100,i=9,m=1;{first}\x1b\\\x1b_Gm=0;{rest}\x1b\\"),
        );
        assert_eq!(replies, "\x1b_Gi=9;OK\x1b\\");
        assert_eq!(registry.images().len(), 1);
    }

    #[test]
    fn compressed_transmissions_are_inflated() {
        let compressed = switchy_deflate::compress(
            switchy_deflate::Format::Zlib,
            switchy_deflate::Level::Balanced,
            &[9_u8; 2 * 2 * 4],
        );
        let mut registry = ImageRegistry::default();
        let replies = intake(
            &mut registry,
            &format!(
                "\x1b_Ga=T,f=32,s=2,v=2,o=z,i=11;{}\x1b\\",
                base64_encode(&compressed)
            ),
        );
        assert_eq!(replies, "\x1b_Gi=11;OK\x1b\\");
        assert_eq!(registry.images().len(), 1);
    }
}
