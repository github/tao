// Copyright 2021-2023 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::{platform::windows::WindowExtWindows, window::WindowBuilder};
use std::cell::RefCell;

/// The thread event target's window class is registered once per process with the window procedure
/// for the first event loop's event type, so every event loop in these tests uses the same type.
type TestEvent = u32;

#[derive(Debug, PartialEq, Eq)]
enum PaintEvent {
  MainEventsCleared,
  Redraw(RootWindowId),
  RedrawEventsCleared,
}

struct Fixture {
  event_loop: EventLoop<TestEvent>,
  events: Rc<RefCell<Vec<PaintEvent>>>,
  first: crate::window::Window,
  second: crate::window::Window,
}

impl Fixture {
  unsafe fn new() -> Self {
    let event_loop = EventLoop::<TestEvent>::new(&mut PlatformSpecificEventLoopAttributes {
      any_thread: true,
      dpi_aware: false,
      ..Default::default()
    });
    let first = WindowBuilder::new()
      .with_title("Tao paint regression A")
      .build(event_loop.window_target())
      .unwrap();
    let second = WindowBuilder::new()
      .with_title("Tao paint regression B")
      .build(event_loop.window_target())
      .unwrap();
    let events = Rc::new(RefCell::new(Vec::new()));
    let received = events.clone();
    let runner = &event_loop.window_target.p.runner_shared;
    runner.set_event_handler(move |event, flow| {
      *flow = ControlFlow::Wait;
      let event = match event {
        Event::MainEventsCleared => PaintEvent::MainEventsCleared,
        Event::RedrawRequested(id) => PaintEvent::Redraw(id),
        Event::RedrawEventsCleared => PaintEvent::RedrawEventsCleared,
        _ => return,
      };
      received.borrow_mut().push(event);
    });
    runner.poll();
    assert!(runner.take_panic_error().is_ok());
    events.borrow_mut().clear();
    Self {
      event_loop,
      events,
      first,
      second,
    }
  }

  fn runner(&self) -> &EventLoopRunnerShared<TestEvent> {
    &self.event_loop.window_target.p.runner_shared
  }

  fn hwnd(window: &crate::window::Window) -> HWND {
    HWND(window.hwnd() as _)
  }
}

/// A native dispatch of the thread event target's `WM_PAINT` can land while a public window's
/// `WM_PAINT` handler owns the redraw flush (`redrawing`) and no user callback is running
/// (`!should_buffer`). The state is entered deterministically here because the OS paint
/// scheduling that would deliver it natively is not reproducible in a test.
#[test]
fn nested_target_paint_preserves_redraw_batch() {
  unsafe {
    let fixture = Fixture::new();
    let runner = fixture.runner();
    let target = runner.thread_msg_target();
    let (first, second) = (
      Fixture::hwnd(&fixture.first),
      Fixture::hwnd(&fixture.second),
    );
    assert_ne!(target, first);
    assert_ne!(target, second);
    assert_ne!(first, second);

    // The outer owner starts the flush, exactly as `flush_paint_messages` does.
    assert!(flush_paint_messages(Some(first), runner));
    assert_eq!(
      (
        runner.redrawing(),
        runner.handling_events(),
        runner.should_buffer()
      ),
      (true, true, false)
    );

    // Nested native dispatch of the target's WM_PAINT between callbacks.
    SendMessageW(target, WM_PAINT, None, None);
    assert!(
      runner.take_panic_error().is_ok(),
      "nested target WM_PAINT panicked during the outer flush"
    );
    assert!(
      runner.redrawing(),
      "nested paint must not complete the flush"
    );
    assert_eq!(*fixture.events.borrow(), [PaintEvent::MainEventsCleared]);

    // Remaining redraws are delivered in order and the owner completes exactly once.
    SendMessageW(second, WM_PAINT, None, None);
    SendMessageW(first, WM_PAINT, None, None);
    runner.redraw_events_cleared();
    assert_eq!(
      *fixture.events.borrow(),
      [
        PaintEvent::MainEventsCleared,
        PaintEvent::Redraw(fixture.second.id()),
        PaintEvent::Redraw(fixture.first.id()),
        PaintEvent::RedrawEventsCleared,
      ]
    );
    assert!(runner.take_panic_error().is_ok());
    assert!(!runner.handling_events());
    assert!(!runner.should_buffer());
    assert_eq!(runner.control_flow(), ControlFlow::Wait);
    runner.reset_runner();
  }
}

/// Control: while the user callback is running, the target's WM_PAINT is buffered.
#[test]
fn target_paint_during_user_callback_is_buffered() {
  unsafe {
    let event_loop = EventLoop::<TestEvent>::new(&mut PlatformSpecificEventLoopAttributes {
      any_thread: true,
      dpi_aware: false,
      ..Default::default()
    });
    let runner = &event_loop.window_target.p.runner_shared;
    let target = runner.thread_msg_target();
    let observed = Rc::new(Cell::new(None));
    let seen = observed.clone();
    let events = Rc::new(RefCell::new(Vec::new()));
    let received = events.clone();
    let callback_runner = runner.clone();
    runner.set_event_handler(move |event, flow| {
      *flow = ControlFlow::Wait;
      match event {
        Event::NewEvents(_) if seen.get().is_none() => {
          seen.set(Some((
            callback_runner.redrawing(),
            callback_runner.should_buffer(),
          )));
          SendMessageW(target, WM_PAINT, None, None);
        }
        Event::RedrawEventsCleared => received.borrow_mut().push(PaintEvent::RedrawEventsCleared),
        _ => {}
      }
    });
    runner.poll();
    assert!(runner.take_panic_error().is_ok());
    assert_eq!(observed.get(), Some((false, true)));
    assert!(events.borrow().is_empty(), "buffered paint must not flush");
    assert!(runner.handling_events());
    runner.reset_runner();
  }
}

/// A user-event message can reach the thread event target before its event is queued (the
/// sending thread is preempted between the two steps). The window procedure must not wait for
/// that thread; the delayed sender here bounds the wait if it does.
#[test]
fn user_event_message_without_a_queued_event_does_not_block() {
  const SENDER_DELAY: std::time::Duration = std::time::Duration::from_secs(3);
  unsafe {
    let event_loop = EventLoop::<TestEvent>::new(&mut PlatformSpecificEventLoopAttributes {
      any_thread: true,
      dpi_aware: false,
      ..Default::default()
    });
    let runner = &event_loop.window_target.p.runner_shared;
    runner.set_event_handler(|_, flow| *flow = ControlFlow::Wait);
    runner.poll();
    assert!(runner.take_panic_error().is_ok());
    let target = runner.thread_msg_target();
    let late_sender = event_loop.create_proxy();
    let sender = std::thread::spawn(move || {
      std::thread::sleep(SENDER_DELAY);
      late_sender.send_event(7).is_ok()
    });

    let started = std::time::Instant::now();
    SendMessageW(target, *USER_EVENT_MSG_ID, None, None);
    let elapsed = started.elapsed();

    assert!(sender.join().unwrap());
    assert!(
      elapsed < SENDER_DELAY / 2,
      "the window procedure waited {elapsed:?} for an event that was not queued"
    );
    assert!(runner.take_panic_error().is_ok());
    runner.reset_runner();
  }
}

/// An event loop that records the user events it delivers and passes each to `react`.
fn user_event_loop(
  mut react: impl FnMut(&EventLoopProxy<TestEvent>, TestEvent) + 'static,
) -> (EventLoop<TestEvent>, Rc<RefCell<Vec<TestEvent>>>) {
  let event_loop = EventLoop::<TestEvent>::new(&mut PlatformSpecificEventLoopAttributes {
    any_thread: true,
    dpi_aware: false,
    ..Default::default()
  });
  let delivered = Rc::new(RefCell::new(Vec::new()));
  let received = delivered.clone();
  let proxy = event_loop.create_proxy();
  let runner = &event_loop.window_target.p.runner_shared;
  unsafe {
    runner.set_event_handler(move |event, flow| {
      *flow = ControlFlow::Wait;
      if let Event::UserEvent(value) = event {
        received.borrow_mut().push(value);
        react(&proxy, value);
      }
    });
    runner.poll();
  }
  assert!(runner.take_panic_error().is_ok());
  (event_loop, delivered)
}

/// Dispatches the messages posted to `window`, the way the event loop's message pump would.
unsafe fn dispatch_posted_messages(window: HWND) {
  let mut msg = MSG::default();
  while PeekMessageW(&mut msg, Some(window), 0, 0, PM_REMOVE).as_bool() {
    DispatchMessageW(&msg);
  }
}

/// A window handle that `PostMessageW` rejects, used to make posting the wake-up message fail.
unsafe fn destroyed_window() -> HWND {
  let window = CreateWindowExW(
    WINDOW_EX_STYLE::default(),
    w!("STATIC"),
    PCWSTR::null(),
    WINDOW_STYLE::default(),
    0,
    0,
    0,
    0,
    None,
    None,
    None,
    None,
  )
  .unwrap();
  DestroyWindow(window).unwrap();
  assert!(!IsWindow(Some(window)).as_bool());
  assert!(PostMessageW(Some(window), *USER_EVENT_MSG_ID, WPARAM(0), LPARAM(0)).is_err());
  window
}

/// When the wake-up message cannot be posted, nothing would deliver the queued event, so
/// `send_event` must hand it back instead of reporting success, and it must not be delivered
/// later by a wake-up meant for another event.
#[test]
fn user_event_is_returned_when_its_wake_up_cannot_be_posted() {
  unsafe {
    let (event_loop, delivered) = user_event_loop(|_, _| {});
    let runner = &event_loop.window_target.p.runner_shared;
    let proxy = event_loop.create_proxy();
    let unreachable = EventLoopProxy {
      target_window: destroyed_window(),
      user_events: proxy.user_events.clone(),
    };

    assert_eq!(proxy.send_event(1), Ok(()));
    assert_eq!(unreachable.send_event(2), Err(EventLoopClosed(2)));
    assert_eq!(proxy.send_event(3), Ok(()));
    dispatch_posted_messages(runner.thread_msg_target());

    assert_eq!(*delivered.borrow(), [1, 3]);
    assert!(runner.take_panic_error().is_ok());
    runner.reset_runner();
  }
}

/// If the event loop takes the event (woken by an earlier message) before the failed sender looks
/// for it, the event was delivered and the sender must not get it back as well.
#[test]
fn user_event_taken_before_a_failed_wake_up_is_not_returned() {
  unsafe {
    let (event_loop, delivered) = user_event_loop(|_, _| {});
    let runner = &event_loop.window_target.p.runner_shared;
    let user_events = event_loop.user_events.upgrade().unwrap();

    let id = user_events.lock().push(4);
    SendMessageW(runner.thread_msg_target(), *USER_EVENT_MSG_ID, None, None);

    assert_eq!(*delivered.borrow(), [4]);
    assert_eq!(user_events.lock().take_back(id), None);
    assert!(runner.take_panic_error().is_ok());
    runner.reset_runner();
  }
}

/// The event handler can send user events while the window procedure delivers them; each is
/// delivered once, in order.
#[test]
fn user_event_sent_from_the_event_handler_is_delivered_once() {
  unsafe {
    let (event_loop, delivered) = user_event_loop(|proxy, value| {
      if value == 5 {
        assert_eq!(proxy.send_event(6), Ok(()));
      }
    });
    let runner = &event_loop.window_target.p.runner_shared;

    assert_eq!(event_loop.create_proxy().send_event(5), Ok(()));
    dispatch_posted_messages(runner.thread_msg_target());

    assert_eq!(*delivered.borrow(), [5, 6]);
    assert!(runner.take_panic_error().is_ok());
    runner.reset_runner();
  }
}

#[test]
fn user_event_sent_after_the_event_loop_is_dropped_is_returned() {
  let (event_loop, _) = user_event_loop(|_, _| {});
  let proxy = event_loop.create_proxy();
  drop(event_loop);
  assert_eq!(proxy.send_event(7), Err(EventLoopClosed(7)));
}
