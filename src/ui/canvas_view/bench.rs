//! Run with `cargo test --release --lib perf_canvas -- --ignored --nocapture`.
//! GPUI's test window measures CPU work through scene construction. All cards
//! share one thumbnail to keep disk I/O, image decoding and GPU timing out.
use super::{tests::test_engine, *};
use crate::layout::{COLUMN_STEP, ESTIMATED_CARD_HEIGHT, V_GAP};
use crate::ui::app::ImageAsset;
use gpui::TestAppContext;
use std::hint::black_box;

fn measure(label: &str, count: u32, mut step: impl FnMut(u32)) {
    let mut batch = || {
        let start = Instant::now();
        for i in 0..count {
            step(i);
        }
        start.elapsed() / count
    };
    batch();
    let mut times = [(); 5].map(|_| batch());
    times.sort_unstable();
    eprintln!("  {label:<12} {:?}", times[2]);
}

#[gpui::test]
#[ignore = "manual CPU benchmark"]
fn perf_canvas(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (directory, engine, receiver) = test_engine();
    let handle = cx.add_window(move |window, cx| {
        let mut view = AppView::new(engine, receiver, window, cx);
        view.codex_models_task.take();
        view
    });
    let picture = directory.path().join("test.png");
    image::RgbaImage::from_pixel(64, 64, image::Rgba([30, 60, 90, 255]))
        .save(&picture)
        .unwrap();
    let row_step = ESTIMATED_CARD_HEIGHT + V_GAP;
    for side in [10usize, 32, 64] {
        let count = side * side;
        handle
            .update(cx, |view, window, cx| {
                eprintln!("{count} cards at {:?}", window.viewport_size());
                view.open_board("board".into(), window, cx);
                view.image_assets.insert(
                    "test.png".into(),
                    ImageAsset {
                        original: picture.clone(),
                        thumbnail: picture.clone(),
                        sprite: picture.clone(),
                    },
                );
                let board = Arc::make_mut(view.board.as_mut().unwrap());
                let id = |i| format!("00000000-0000-0000-0000-{i:012}");
                board.nodes = (0..count)
                    .map(|i| {
                        let mut node = board.nodes[0].clone();
                        node.id = id(i);
                        node.prompt =
                            format!("A pencil drawing of a sailboat in the ocean no. {i}");
                        node.x = Some((i % side) as f32 * COLUMN_STEP);
                        node.y = Some((i / side) as f32 * row_step);
                        node.created_at = i as i64;
                        node.parent_id = i.checked_sub(side).map(id);
                        node.images = vec!["test.png".into()];
                        node
                    })
                    .collect();
                view.refresh_layout(cx);
                measure("hit test", 500, |i| {
                    let pointer = point(px((i % 16) as f32 * 65.), px((i % 5) as f32 * 100.));
                    black_box(view.canvas_node_at(black_box(pointer)));
                });
                measure("layout", 5, |_| view.refresh_layout(cx));
                measure("placement", 3, |i| {
                    let center = (side / 2) as f32;
                    let anchor = Position {
                        x: center * COLUMN_STEP + i as f32,
                        y: center * row_step,
                    };
                    black_box(view.free_position(anchor, 1, ESTIMATED_CARD_HEIGHT));
                });
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();

        for mode in ["pan", "zoom", "drag", "lightbox"] {
            handle
                .update(cx, |view, window, cx| {
                    view.zoom_settled = mode != "zoom";
                    view.zoom = 1.;
                    view.camera_x = 80.;
                    if mode == "drag" {
                        view.canvas_mouse_down(
                            &MouseDownEvent {
                                position: point(px(100.), px(100.)),
                                button: MouseButton::Left,
                                ..Default::default()
                            },
                            window,
                            cx,
                        );
                        assert!(matches!(view.drag, Some(DragState::Node { .. })));
                    }
                    if mode == "lightbox" {
                        view.drag = None;
                        view.open_lightbox(
                            view.canvas_nodes[count - 2].node.id.clone(),
                            "test.png".into(),
                            window,
                            cx,
                        );
                    }
                    cx.notify();
                })
                .unwrap();
            cx.run_until_parked();
            measure(mode, 25, |i| {
                handle
                    .update(cx, |view, window, cx| {
                        let delta = i as f32;
                        match mode {
                            "pan" => view.camera_x = 80. + delta,
                            "zoom" => view.zoom = 0.22 + 0.002 * delta,
                            "drag" => view.mouse_move(
                                &MouseMoveEvent {
                                    position: point(px(105. + delta), px(105. + delta)),
                                    pressed_button: Some(MouseButton::Left),
                                    ..Default::default()
                                },
                                window,
                                cx,
                            ),
                            _ => {
                                if let Overlay::Lightbox(lightbox) = &mut view.overlay {
                                    lightbox.zoom = 2.;
                                    lightbox.pan_x = delta;
                                }
                            }
                        }
                        cx.notify();
                    })
                    .unwrap();
                cx.update_window(handle.into(), |_, window, cx| window.draw(cx).clear(cx))
                    .unwrap();
            });
        }
    }
}
