netscope
========

Live view of your network connection state, in a terminal.

Run it when something feels off. It pings 1.1.1.1 and 8.8.8.8 every
second, tracks total traffic in/out, and takes a full snapshot of
interfaces, DNS, traceroute, Wi-Fi, and a throughput probe. No sudo,
no admin, no daemon. It uses the system tools you already trust
(ping, tracert, netsh, ipconfig) and draws the result.

Build
-----

    cargo build --release

Or double-click build-and-run.bat on Windows. It builds, copies the
binary to netscope.exe, and launches it. netscope.exe in the project
root is the same binary; double-click that directly.

Requires a Rust toolchain (rustup.rs). Windows is the primary target.


Run
---

    netscope                interactive TUI
    netscope --once         print one snapshot as text, exit 0
    netscope --no-live      disable continuous ping/traffic
    netscope --live-interval 2
    netscope --count 8 --target 9.9.9.9 --target example.com
    netscope --no-throughput
    netscope --refresh 10   snapshot refresh seconds (default 30)


Controls
--------

    q / Esc        quit (Esc closes help first)
    r              refresh snapshot now
    Tab            next section
    Up / Down      scroll (also j / k, PgUp / PgDn, Home / End)
    ?              help


Sections
--------

    Interfaces   addresses, gateways, DNS servers, link state
    Traffic      live down/up rates and totals, sparklines
    Wi-Fi        SSID, signal, channel, link rates
    DNS          resolution time and answers per server
    Ping         live latency history, latest/avg/loss
    Traceroute   hop RTTs to the trace target
    Throughput   one timed download, Mbps
    Errors       anything a collector could not do


Notes
-----

Colors encode health: green good, yellow degraded, red bad, dim
unknown. A collection that stalls for over two minutes is abandoned
and says so; press r to retry. --once always exits 0: failures are
data, printed under ERRORS.


License
-------

MIT
