# Configuration Options

## `auto_approve_requests`

Boolean, defaults to `false`. When set to `true`, t2code automatically allows all approval requests.

## `threads_per_directory`

The menu sorts directories by their most recent thread activity. Within each directory, the newest activity comes first. Threads without a timestamp appear last in listing order.

Integer, defaults to `5`. The thread menu shows this many threads per working directory and collapses the rest. Press `a` to show or hide the collapsed threads. Running threads, threads waiting for approval, unread threads, and the current thread are always shown and do not count toward the limit. Set it to `0` to show all threads.
