//! Poll, select, epoll and the waits beside them: who wakes, and when.

#![no_std]
#![no_main]

guest::cases!(
    epoll,
    epollnest,
    select,
    closedwait,
    ownevent,
    staleawait,
    stdinpoll,
    zeroread,
    manychannels,
    pollhandoff,
    timeoutonce,
    inotify,
    spinsleeper
);
