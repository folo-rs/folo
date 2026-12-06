# Task storage

Each worker group owns a heterogeneous object pool that routes task layouts to reusable
slots. Allocation is serialized because the pool facade is not shareable between threads.
The resulting owning handles can be queued, executed and released on worker threads
without holding or revisiting the allocation lock.

Task slot reservation happens while the allocation lock is held. Initialization and type
erasure happen after the lock is released so moving or dropping caller-owned task state
cannot poison shared allocator state. Workers obtain pinned access through the owning
handle, execute the task and then release the individual slot for reuse.

Task wrappers own execution and result delivery. Shared panic-disposal helpers isolate
user payload destruction from both task handling and pool cleanup.

Result channels use a separate typed pool because their layout and lifecycle do not
require heterogeneous task storage. Joined wrappers retain the original body and sender
together until execution consumes them. Dropping an unexecuted wrapper sends cancellation
with the original body, completing pending handles even while schedulers retain the registry.
After clean shutdown, joined submissions deliver the same cancellation directly without
preparing a task for timing or execution.
Only cancellation boxes the body; normal execution uses the existing pooled task slot.
The recovery API hides that storage behind an opaque callable type so storage choices remain
internal to the implementation.
Recovering the owning heterogeneous slot would require moving ownership out of the queue's
handle rather than cancellation from the stored wrapper's destructor.

The public error owns its recovery state separately from its shared diagnostic source:
task captures and panic payloads need only be `Send`, not `Sync`. Error inspection exposes
no user state; extraction consumes the error. Task panic payloads retain their owning wrapper
with protected disposal, so dropping either channel endpoint or an unobserved panic error
cannot turn its payload destructor into an infrastructure failure. Extracting a panic transfers
disposal responsibility to the caller. Cancelled captures live in the result until recovery
or disposal, rather than being destroyed by queue draining while a handle remains alive.

Diagnostic conversion drops the recovery state and moves the existing `OhnoCore` into a private
payload-free error. This preserves diagnostic ownership without formatting it into a new message
or making recovery payloads `Sync`. The public conversion exposes only standard error bounds;
the executable examples enable application-error support through development dependencies.
