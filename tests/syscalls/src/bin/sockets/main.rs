//! Sockets: Unix, internet and netlink, and the fds they pass.

#![no_std]
#![no_main]

guest::cases!(unix, inet, anyaddr, backlog, msgtrunc, netlink, ifconf, scmchain, scmmax);
