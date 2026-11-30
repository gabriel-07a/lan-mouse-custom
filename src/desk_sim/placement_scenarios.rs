//! The two PCs keep complementary placements of each other: the newer
//! placement the user set on either PC wins, mirrored on the other.

use std::time::Duration;

use input_capture::Position;
use lan_mouse_ipc::{EdgeMapping, Position as IpcPosition};
use tokio::task::LocalSet;

use super::Desk;

fn placement(desk: &Desk, name: &str) -> (IpcPosition, EdgeMapping, Option<u64>) {
    let (_, config, _) = desk.pc(name).clients.get_client_states()[0].clone();
    (config.pos, config.edge_mapping, config.placement_changed_at)
}

#[tokio::test(flavor = "current_thread")]
async fn the_newer_placement_wins_mirrored_on_the_other_pc() {
    LocalSet::new()
        .run_until(async {
            // A places B on its right, literal, set later; B wrongly places A
            // on its right too, set earlier.
            let desk = Desk::builder()
                .pc("A", 1920, 1080)
                .pc("B", 1920, 1080)
                .place("B", Position::Right, "A")
                .place("A", Position::Right, "B")
                .config(
                    "A",
                    "placement_changed_at = 2000\nedge_mapping = { mode = \"literal\", offset = 100 }",
                )
                .config("B", "placement_changed_at = 1000")
                .start()
                .await;
            desk.wait_until(
                "B adopts A's placement, mirrored",
                Duration::from_secs(15),
                |desk| placement(desk, "B").2 == Some(2000),
            )
            .await;
            assert_eq!(
                placement(&desk, "B"),
                (
                    IpcPosition::Left,
                    EdgeMapping::Literal { offset: -100 },
                    Some(2000)
                )
            );
            // B's echo of the same placement must not change A back.
            tokio::time::sleep(Duration::from_secs(4)).await;
            assert_eq!(
                placement(&desk, "A"),
                (
                    IpcPosition::Right,
                    EdgeMapping::Literal { offset: 100 },
                    Some(2000)
                )
            );
            assert_eq!(placement(&desk, "B").0, IpcPosition::Left);
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn placements_never_set_are_left_alone() {
    LocalSet::new()
        .run_until(async {
            let desk = Desk::builder()
                .pc("A", 1920, 1080)
                .pc("B", 1920, 1080)
                .place("B", Position::Right, "A")
                .place("A", Position::Left, "B")
                .start()
                .await;
            tokio::time::sleep(Duration::from_secs(4)).await;
            assert_eq!(
                placement(&desk, "A"),
                (IpcPosition::Right, EdgeMapping::Proportional, None)
            );
            assert_eq!(
                placement(&desk, "B"),
                (IpcPosition::Left, EdgeMapping::Proportional, None)
            );
        })
        .await;
}
