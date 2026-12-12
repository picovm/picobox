//! Signals: their delivery, masks, siginfo, alarms, and pid 1's.

#![no_std]
#![no_main]

guest::cases!(
    signals,
    sigshared,
    sigthread,
    sigunblock,
    sentsiginfo,
    childinfo,
    alarmdue,
    alarmmax,
    waitmask,
    maskretry,
    vforksig,
    pid1signals,
    killmany,
    faultctx
);
