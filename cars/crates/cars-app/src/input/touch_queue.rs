// SPDX-License-Identifier: GPL-3.0-only
// Derived from ChairPlay (io/github/numberonebot/chairplay/input/TouchQueue.kt).

use std::collections::VecDeque;

use cars_session::TouchPoint;
use parking_lot::Mutex;

use crate::input::touch_contacts::TouchFrame;

/// Frames waiting for the socket. A mouse reports far more often than a slow socket drains, so a move that
/// finds another move at the tail replaces it: each frame carries every finger, so only the latest matters. A
/// press is never merged and a release is never dropped, so their order around the moves is kept.
#[derive(Default)]
pub struct TouchQueue {
    frames: Mutex<VecDeque<TouchFrame>>,
}

impl TouchQueue {
    pub fn new() -> Self {
        TouchQueue::default()
    }

    pub fn offer(&self, frame: TouchFrame) {
        let mut frames = self.frames.lock();
        if frame.moved && frames.back().is_some_and(|tail| tail.moved) {
            frames.pop_back();
        }
        frames.push_back(frame);
    }

    pub fn poll(&self) -> Option<Vec<TouchPoint>> {
        self.frames.lock().pop_front().map(|frame| frame.points)
    }

    /// Drops what has not been sent; the next gesture starts clean.
    pub fn clear(&self) {
        self.frames.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(points: &[(i32, f64, bool)], moved: bool) -> TouchFrame {
        TouchFrame {
            points: points
                .iter()
                .map(|&(id, x, down)| TouchPoint { id, x, y: 0.5, down })
                .collect(),
            moved,
        }
    }

    #[test]
    fn keeps_the_press_the_latest_move_and_the_release_in_order() {
        let queue = TouchQueue::new();
        queue.offer(frame(&[(0, 0.1, true)], false));
        for i in 1..=1000 {
            queue.offer(frame(&[(0, 0.1 + f64::from(i) / 10000.0, true)], true));
        }
        queue.offer(frame(&[(0, 0.2, false)], false));
        assert_eq!(queue.poll(), Some(frame(&[(0, 0.1, true)], false).points));
        assert_eq!(queue.poll(), Some(frame(&[(0, 0.2, true)], true).points));
        assert_eq!(queue.poll(), Some(frame(&[(0, 0.2, false)], false).points));
        assert!(queue.poll().is_none());
    }

    #[test]
    fn never_merges_a_move_into_a_press_or_a_release() {
        let queue = TouchQueue::new();
        queue.offer(frame(&[(0, 0.1, true)], false));
        queue.offer(frame(&[(0, 0.2, true)], true));
        queue.offer(frame(&[(0, 0.2, true), (1, 0.7, true)], false));
        queue.offer(frame(&[(0, 0.3, true), (1, 0.7, true)], true));
        queue.offer(frame(&[(0, 0.3, false), (1, 0.7, true)], false));
        queue.offer(frame(&[(1, 0.6, true)], true));
        let sizes: Vec<usize> = std::iter::from_fn(|| queue.poll()).map(|points| points.len()).collect();
        assert_eq!(sizes, vec![1, 1, 2, 2, 2, 1]);
    }

    #[test]
    fn clear_drops_what_was_not_sent() {
        let queue = TouchQueue::new();
        queue.offer(frame(&[(0, 0.1, true)], false));
        queue.clear();
        assert!(queue.poll().is_none());
    }
}
