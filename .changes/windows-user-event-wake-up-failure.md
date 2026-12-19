---
"tao": patch
---

On Windows, `EventLoopProxy::send_event` now returns the event in an error when the event loop cannot be woken up to receive it, instead of reporting success for an event that is never delivered.
