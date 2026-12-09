# Working on Vicinal

Implement built-in policies as if they lived in a downstream crate. They may share private
policy helpers, but must interact with the pool only through APIs available to a custom policy
using `vicinal`. Do not special-case a built-in in the registry or worker loop. If a built-in
needs a capability the public policy API cannot express, design it for custom policies too.

Keep the distinction between queue admission, worker setup and eager construction when changing
startup or failure handling. See
[scheduling and lifecycle](docs/design/scheduling-and-lifecycle.md#scheduling) and
[affinity and failure coordination](docs/implementation/worker-lifecycle.md#affinity-and-failure-coordination).
