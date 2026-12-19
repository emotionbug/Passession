//! Combine planar audio streams, buffering each route independently.

use crate::audio::AudioBuffer;
use std::{
    collections::VecDeque,
    sync::{
        mpsc::{channel, Receiver, SendError, Sender},
        Arc, Mutex, TryLockError,
    },
};

#[derive(Clone)]
pub struct AudioStreamSender {
    stream_send: Sender<(u64, AudioBuffer)>,
}

#[derive(Clone)]
pub struct AudioStreamReceiver(Arc<ReceiverInner>);

struct ReceiverInner {
    // Waiting for the next packet must not lock the playback queue.
    stream_recv: Mutex<Receiver<(u64, AudioBuffer)>>,
    routes: Mutex<Vec<AudioRoute>>,
    min_buf: usize,
    max_buf: usize,
}

#[derive(Default)]
struct AudioRoute {
    id: u64,
    start_offset: usize,
    // Unread frames only, excluding the consumed prefix of the first buffer.
    available: usize,
    buffers: VecDeque<AudioBuffer>,
}

impl AudioStreamSender {
    pub fn create_pair(min_buf: usize, max_buf: usize) -> (AudioStreamSender, AudioStreamReceiver) {
        let (stream_send, stream_recv) = channel();
        (
            AudioStreamSender { stream_send },
            AudioStreamReceiver(Arc::new(ReceiverInner {
                stream_recv: Mutex::new(stream_recv),
                routes: Mutex::new(Vec::new()),
                min_buf,
                max_buf,
            })),
        )
    }

    pub fn send(
        &self,
        route_id: u64,
        buffer: AudioBuffer,
    ) -> Result<(), SendError<(u64, AudioBuffer)>> {
        self.stream_send.send((route_id, buffer))
    }
}

impl AudioStreamReceiver {
    pub fn num_routes(&self) -> usize {
        self.0.routes.lock().unwrap().len()
    }

    pub fn route_id(&self, route_num: usize) -> u64 {
        self.0.routes.lock().unwrap()[route_num].id
    }

    pub fn try_recv_stream(&mut self) {
        let receiver = match self.0.stream_recv.try_lock() {
            Ok(receiver) => receiver,
            Err(TryLockError::WouldBlock) => return,
            Err(TryLockError::Poisoned(err)) => panic!("{err}"),
        };
        if let Ok(first) = receiver.try_recv() {
            self.enqueue(first, &receiver);
        }
    }

    pub fn recv_stream(&mut self) {
        let receiver = self.0.stream_recv.lock().unwrap();
        if let Ok(first) = receiver.recv() {
            self.enqueue(first, &receiver);
        }
    }

    fn enqueue(&self, first: (u64, AudioBuffer), receiver: &Receiver<(u64, AudioBuffer)>) {
        let mut routes = self.0.routes.lock().unwrap();
        for (id, buffer) in std::iter::once(first).chain(receiver.try_iter()) {
            let route = match routes.iter_mut().find(|route| route.id == id) {
                Some(route) => route,
                None => {
                    routes.push(AudioRoute {
                        id,
                        ..Default::default()
                    });
                    routes.last_mut().unwrap()
                }
            };
            if buffer.frame_count() != 0 && buffer.channel_count() != 0 {
                route.available += buffer.frame_count();
                route.buffers.push_back(buffer);
            }
        }
    }

    pub fn read_buffer(&mut self, route_num: usize, output: &mut AudioBuffer) -> usize {
        let frames = output.frame_count();
        if frames == 0 || output.channel_count() == 0 {
            return 0;
        }
        let mut routes = self.0.routes.lock().unwrap();
        let Some(route) = routes.get_mut(route_num) else {
            return 0;
        };
        if route.available < frames.saturating_mul(self.0.min_buf) {
            return 0;
        }

        // Drop entire stale packets only when the desired tail still fits.
        // With no buffering requested, keep at least the newest packet.
        let keep = frames.saturating_mul(self.0.max_buf).max(1);
        while route.available > keep {
            let unread = route.buffers[0].frame_count() - route.start_offset;
            if route.available - unread < keep {
                break;
            }
            route.available -= unread;
            route.start_offset = 0;
            route.buffers.pop_front();
        }

        let mut written = 0;
        while written < frames {
            let Some(input) = route.buffers.front() else {
                break;
            };
            let start = route.start_offset;
            let count = (input.frame_count() - start).min(frames - written);
            for channel in 0..output.channel_count() {
                let source = input.channel(channel.min(input.channel_count() - 1));
                output.channel_mut(channel)[written..written + count]
                    .copy_from_slice(&source[start..start + count]);
            }
            written += count;
            route.available -= count;
            route.start_offset += count;
            if route.start_offset == input.frame_count() {
                route.start_offset = 0;
                route.buffers.pop_front();
            }
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_packets_preserve_channels_routes_and_underflow() {
        let (tx, mut rx) = AudioStreamSender::create_pair(1, 4);
        tx.send(9, AudioBuffer::from_data(vec![1., 2., 3., 4., 5., 6.], 2))
            .unwrap();
        tx.send(7, AudioBuffer::from_data(vec![8., 9.], 1)).unwrap();
        rx.recv_stream();
        assert_eq!((rx.num_routes(), rx.route_id(1)), (2, 7));
        let mut out = AudioBuffer::new_with_size(2, 2);
        assert_eq!(rx.read_buffer(0, &mut out), 2);
        assert_eq!(out.data, [1., 2., 4., 5.]);
        assert_eq!(rx.read_buffer(0, &mut out), 0);
        assert_eq!(rx.read_buffer(1, &mut out), 2);
        assert_eq!(out.data, [8., 9., 8., 9.]);
        tx.send(9, AudioBuffer::from_data(vec![7.], 1)).unwrap();
        rx.try_recv_stream();
        assert_eq!(rx.read_buffer(0, &mut out), 2);
        assert_eq!(out.data, [3., 7., 6., 7.]);
    }

    #[test]
    fn backlog_discards_a_partial_head_at_the_exact_limit() {
        let (tx, mut rx) = AudioStreamSender::create_pair(1, 2);
        tx.send(0, AudioBuffer::from_data(vec![0., 1., 2.], 1))
            .unwrap();
        rx.try_recv_stream();
        let mut out = AudioBuffer::new_with_size(2, 1);
        assert_eq!(rx.read_buffer(0, &mut out), 2);
        for packet in [[3., 4.], [5., 6.]] {
            tx.send(0, AudioBuffer::from_data(packet.into(), 1))
                .unwrap();
        }
        rx.try_recv_stream();
        assert_eq!(rx.read_buffer(0, &mut out), 2);
        assert_eq!(out.data, [3., 4.]);
        assert_eq!(rx.read_buffer(0, &mut out), 2);
        assert_eq!(out.data, [5., 6.]);
    }

    #[test]
    fn unbuffered_empty_and_short_reads_do_not_consume_future_samples() {
        let (tx, mut rx) = AudioStreamSender::create_pair(0, 0);
        tx.send(0, AudioBuffer::default()).unwrap();
        rx.try_recv_stream();
        let mut out = AudioBuffer::new_with_size(2, 1);
        assert_eq!(rx.read_buffer(0, &mut out), 0);
        tx.send(0, AudioBuffer::from_data(vec![3.], 1)).unwrap();
        tx.send(0, AudioBuffer::from_data(vec![4.], 1)).unwrap();
        rx.try_recv_stream();
        assert_eq!(rx.read_buffer(0, &mut AudioBuffer::default()), 0);
        assert_eq!(rx.read_buffer(0, &mut out), 1);
        assert_eq!(out.data, [4., 0.]);
        assert_eq!(rx.read_buffer(0, &mut out), 0);
    }
}
