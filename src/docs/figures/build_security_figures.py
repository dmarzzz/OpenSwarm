#!/usr/bin/env python3
"""Build the two security figures as SVG: the native host in Linux/KVM terms, and the agent's view from inside.

    python3 -I src/docs/figures/build_security_figures.py      # writes native-host.svg and agent-view.svg here

Every label is a fact from the code or the subsystem docs: the jail layout and vsock ports from
src/rust/docs/SANDBOXES.md and src/docs/RUST_WORLD_GUESTS.md (3c), the identities and seccomp policy from
src/docs/RUST_GUEST.md (1, 5), the edge's headers from src/rust/docs/EDGE.md, the service uids from
openswarm-service-auth, the probes from src/rust/docs/GUEST.md. Change a fact there first, then here.
"""

from __future__ import annotations

from pathlib import Path
from xml.sax.saxutils import escape

HERE = Path(__file__).resolve().parent

INK = "#1f2328"
DIM = "#59636e"
TRUST = "#0a7a55"      # trusted: the host, root, OpenSwarm's own services
KERN = "#57606a"       # a kernel boundary (guest kernel, KVM)
HOSTILE = "#bc4c00"    # untrusted: agent code and world code
WASH_T = "#eef7f2"
WASH_H = "#fff4ec"
WASH_G = "#f6f8fa"

STYLE = f"""<style>
text{{font-family:-apple-system,BlinkMacSystemFont,"Segoe UI","Helvetica Neue",Helvetica,Arial,sans-serif;fill:{INK};font-size:13px}}
.m{{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:12px}}
.s{{fill:{DIM};font-size:12px}}
.ms{{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:11.5px;fill:{DIM}}}
.h{{font-weight:600;font-size:14px}}
.H{{font-weight:600;font-size:20px}}
.cap{{fill:{DIM};font-size:12px;letter-spacing:.6px;font-weight:600}}
.t{{fill:{TRUST}}} .x{{fill:{HOSTILE}}} .k{{fill:{KERN}}}
</style>"""


class Svg:
    def __init__(self, w: int, h: int, title: str, desc: str):
        self.w, self.h = w, h
        self.parts = [
            f'<svg xmlns="http://www.w3.org/2000/svg" xml:space="preserve" width="{w}" height="{h}" viewBox="0 0 {w} {h}" role="img" '
            f'aria-labelledby="t d">',
            f'<title id="t">{escape(title)}</title><desc id="d">{escape(desc)}</desc>',
            '<defs>'
            + "".join(
                f'<marker id="a{n}" viewBox="0 0 10 10" refX="9" refY="5" markerWidth="7" markerHeight="7" '
                f'orient="auto-start-reverse"><path d="M0 0L10 5L0 10z" fill="{c}"/></marker>'
                for n, c in (("i", INK), ("t", TRUST), ("x", HOSTILE), ("d", DIM))
            )
            + "</defs>",
            STYLE,
            f'<rect x="0" y="0" width="{w}" height="{h}" fill="#ffffff"/>',
        ]

    def rect(self, x, y, w, h, stroke=INK, fill="#ffffff", sw=1.25, dash=None, r=6):
        d = f' stroke-dasharray="{dash}"' if dash else ""
        self.parts.append(
            f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{r}" fill="{fill}" stroke="{stroke}" '
            f'stroke-width="{sw}"{d}/>'
        )

    def text(self, x, y, s, cls="", anchor="start"):
        a = f' text-anchor="{anchor}"' if anchor != "start" else ""
        c = f' class="{cls}"' if cls else ""
        self.parts.append(f'<text x="{x}" y="{y}"{c}{a}>{escape(s)}</text>')

    def lines(self, x, y, items, step=17, cls=""):
        for i, s in enumerate(items):
            if isinstance(s, tuple):
                self.text(x, y + i * step, s[0], s[1])
            else:
                self.text(x, y + i * step, s, cls)

    def path(self, d, color=INK, marker="i", sw=1.5, dash=None, both=False):
        m = f' marker-end="url(#a{marker})"' if marker else ""
        if both and marker:
            m += f' marker-start="url(#a{marker})"'
        da = f' stroke-dasharray="{dash}"' if dash else ""
        self.parts.append(f'<path d="{d}" fill="none" stroke="{color}" stroke-width="{sw}"{da}{m}/>')

    def pill(self, x, y, s, color=INK, cls="m"):
        w = 7.2 * len(s) + 14
        self.rect(x, y - 13, w, 19, stroke=color, fill="#ffffff", sw=1, r=9)
        self.text(x + 7, y + 1, s, cls)
        return w

    def save(self, name):
        (HERE / name).write_text("\n".join(self.parts + ["</svg>"]) + "\n", encoding="utf-8")


def native_host():
    s = Svg(
        1440, 830,
        "Isolation layers for each agent on a Linux/KVM host",
        "Each agent sits inside four nested walls: a jail made by the Firecracker jailer (chroot, its own uid, an "
        "empty network namespace, a cgroup), a seccomp-filtered Firecracker VMM, its own KVM guest kernel with no "
        "network device, and uid 1000 with no capabilities and a seccomp filter. Each wall is marked with what it "
        "stops: host files, the host kernel, the internet, root and other processes. The agent's only way out is one "
        "line through every wall (loopback port 4000, vsock port 4000, a unix socket in the jail) to a root relay "
        "that checks the caller's uid, then the edge, which stamps the agent's identity and an HMAC tag on every "
        "request and routes it to the world server or the gateway, the only process that reaches the internet. "
        "Inside the innermost wall the agent can touch almost nothing: two size-capped tmpfs directories it can write, "
        "/work and /tmp, a read-only root, and one socket, 127.0.0.1:4000. There is no network device, no key, no "
        "setuid binary and no other process it can see. Every agent gets its own copy of these walls. The world "
        "program runs behind the same walls, live and replay, connected to the world server and the Witness.",
    )
    s.parts.append('<style>.lab{font-size:12px;font-weight:600;letter-spacing:.8px}'
                   '.port{font-family:ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;font-size:11px;fill:' + HOSTILE + '}'
                   '.node{font-weight:600;font-size:15px}.chip{font-size:11.5px;font-weight:600;fill:#cf222e}</style>')
    s.parts.append('<defs>' + "".join(
        f'<marker id="b{n}" viewBox="0 0 10 10" refX="8" refY="5" markerUnits="userSpaceOnUse" markerWidth="16" '
        f'markerHeight="16" orient="auto"><path d="M0 0L10 5L0 10z" fill="{c}"/></marker>'
        for n, c in (("t", TRUST), ("x", HOSTILE))) + '</defs>')
    s.text(30, 40, "Every agent: four walls, one way out", "H")

    s.rect(20, 66, 1270, 750, stroke=TRUST, fill="#fcfefd", sw=2, r=12)
    s.text(38, 90, "LINUX HOST  ·  KVM", "lab t")

    def chip(x_right, y, text):
        w = 6.6 * len(text) + 18
        s.rect(x_right - w, y - 11, w, 22, stroke="#cf222e", fill="#ffffff", sw=1.2, r=11)
        s.text(x_right - w / 2, y + 4, text, "chip", anchor="middle")

    # every agent gets its own set of walls: the copies behind
    for k in (2, 1):
        s.rect(60 - 13 * k, 130 - 13 * k, 540, 560, stroke="#c4cbd2", fill="#ffffff", sw=1, dash="5 5", r=14)
    s.text(60, 718, "× N agents, each with its own set of walls", "s")

    walls = [
        (60, 130, 540, 560, TRUST, "#ffffff", "JAIL", "chroot · own uid · netns · cgroup", "✗ host files"),
        (96, 166, 468, 488, KERN, WASH_G, "FIRECRACKER VMM", "seccomp-filtered", "✗ host kernel"),
        (132, 202, 396, 416, KERN, "#ffffff", "GUEST KERNEL", "own kernel · read-only root", "✗ internet: no NIC"),
        (168, 238, 324, 344, HOSTILE, WASH_H, "UID 1000", "no caps · seccomp", "✗ root · ptrace · mounts"),
    ]
    for x, y, w, h, c, f, lab, sub, stops in walls:
        s.rect(x, y, w, h, stroke=c, fill=f, sw=2.2, r=14)
        s.text(x + 16, y + 23, lab, "lab" + (" t" if c == TRUST else " x" if c == HOSTILE else " k"))
        s.text(x + 16 + 8.2 * len(lab) + 14, y + 23, sub, "s")
    for x, y, w, h, c, f, lab, sub, stops in walls:
        chip(x + w - 14, y, stops)

    # the agent and everything it can touch
    cx, cy = 330, 322
    s.parts.append(f'<circle cx="{cx}" cy="{cy}" r="44" fill="#ffffff" stroke="{HOSTILE}" stroke-width="2.5"/>')
    s.text(cx, cy - 1, "agent-7", "node x", anchor="middle")
    s.text(cx, cy + 17, "any CLI agent", "s", anchor="middle")

    s.text(188, 396, "ALL IT CAN TOUCH", "lab x")

    def item(x, y, tag, label, w, fill, stroke):
        s.rect(x, y - 15, w, 26, stroke=stroke, fill=fill, sw=1.4, r=6)
        s.text(x + 8, y + 3, tag, "ms")
        s.text(x + 34, y + 3, label, "m")

    item(188, 425, "rw", "/work", 130, "#ffffff", HOSTILE)
    item(328, 425, "rw", "/tmp", 130, "#ffffff", HOSTILE)
    s.text(188, 448, "two tmpfs mounts, size-capped", "s")
    item(188, 478, "ro", "/  the pinned image", 270, "#f6f8fa", "#afb8c1")
    item(188, 520, "→", "127.0.0.1:4000", 200, "#ffffff", HOSTILE)
    s.text(188, 558, "Nothing else: no NIC, no key, no setuid,", "s x")
    s.text(188, 574, "no other process it can see.", "s x")

    # the one way out starts at its one socket: orange (untrusted bytes) until the relay, green (tagged) after
    y = 520
    s.parts.append(f'<path d="M388 {y} L640 {y}" stroke="{HOSTILE}" stroke-width="5" fill="none" stroke-linecap="round"/>')
    for wx, port in ((492, "lo :4000"), (528, "vsock :4000"), (564, "v.sock_4000"), (600, "unix socket")):
        s.parts.append(f'<circle cx="{wx}" cy="{y}" r="6" fill="#ffffff" stroke="{HOSTILE}" stroke-width="2.5"/>')
        s.parts.append(f'<text class="port" transform="translate({wx + 7} {y - 13}) rotate(-60)">{port}</text>')

    def node(x, y, w, title, sub, color=TRUST, fill="#ffffff"):
        s.rect(x, y, w, 62, stroke=color, fill=fill, sw=1.8, r=10)
        s.text(x + w / 2, y + 27, title, "node", anchor="middle")
        s.text(x + w / 2, y + 47, sub, "s", anchor="middle")

    node(640, y - 31, 150, "root relay", "checks caller uid", fill=WASH_T)
    node(860, y - 31, 150, "edge", "identity = socket")
    s.parts.append(f'<path d="M790 {y} L852 {y}" stroke="{TRUST}" stroke-width="5" fill="none" marker-end="url(#bt)"/>')
    s.text(825, y + 50, "+ agent-7", "s t", anchor="middle")
    s.text(825, y + 66, "+ HMAC tag", "s t", anchor="middle")

    node(1110, 230, 150, "world server", "the engine")
    node(1110, 120, 150, "Witness", "verifies replay")
    node(1110, 700, 150, "gateway", "holds the key")
    s.parts.append(f'<path d="M1010 {y - 10} L1060 {y - 10} L1060 310 L1150 310 L1150 300" stroke="{TRUST}" stroke-width="4" fill="none" marker-end="url(#bt)"/>')
    s.parts.append(f'<path d="M1010 {y + 10} L1060 {y + 10} L1060 650 L1185 650 L1185 692" stroke="{TRUST}" stroke-width="4" fill="none" marker-end="url(#bt)"/>')
    s.path("M1185 230 L1185 182", color=TRUST, marker="t", sw=1.8, both=True)
    s.text(1195, 212, "acks", "s t")

    s.rect(1310, 700, 118, 62, stroke=INK, fill="#ffffff", sw=1.8, r=10)
    s.text(1369, 727, "model", "node", anchor="middle")
    s.text(1369, 747, "provider", "s", anchor="middle")
    s.parts.append(f'<path d="M1260 731 L1302 731" stroke="{TRUST}" stroke-width="4" fill="none" marker-end="url(#bt)"/>')
    s.text(1185, 785, "the only egress", "s t", anchor="middle")

    # facts, out of band
    s.rect(150, 588, 210, 22, stroke=TRUST, fill=WASH_T, sw=1.3, r=11)
    s.text(164, 604, "PID 1 · root · 26 probes", "s t")
    s.path(f"M360 599 L700 599 L700 {y + 31}", color=DIM, marker="d", dash="5 4", sw=1.6)
    s.text(692, 592, "facts :4001", "s", anchor="end")

    def mini(x, y, label, color=HOSTILE, w=150, h=86):
        for i, (c, f) in enumerate(((TRUST, "#ffffff"), (KERN, WASH_G), (KERN, "#ffffff"), (color, WASH_H))):
            d = i * 9
            s.rect(x + d, y + d, w - 2 * d, h - 2 * d, stroke=c, fill=f, sw=1.5, r=10)
        s.text(x + w / 2, y + h / 2 + 5, label, "s x", anchor="middle")

    # the world program, walled the same way
    mini(760, 96, "world · replay", w=170, h=90)
    mini(760, 206, "world · live", w=170, h=90)
    s.path("M930 141 L1110 141", color=TRUST, marker="t", sw=2)
    s.path("M930 251 L1110 251", color=TRUST, marker="t", sw=2)
    s.text(845, 318, "world code: the same walls", "s", anchor="middle")

    for i, (c, f, label) in enumerate(((TRUST, WASH_T, "trusted"), (KERN, WASH_G, "kernel boundary"),
                                       (HOSTILE, WASH_H, "untrusted"))):
        x = 60 + i * 150
        s.rect(x, 770, 18, 18, stroke=c, fill=f, sw=1.6, r=4)
        s.text(x + 26, 784, label, "s")
    s.save("native-host.svg")


def agent_view():
    s = Svg(
        1440, 900,
        "What an OpenSwarm agent sees from inside its sandbox",
        "From inside, the agent is a process with uid 1000 in its own microVM. Its filesystem has a writable /work "
        "and /tmp and a read-only root; root's directories, the runner's and the control socket are closed to it. "
        "Its only network interface is lo and its only reachable address is 127.0.0.1:4000, where the swarm tool "
        "and its model client talk to the world and the model. A request it sends with a forged identity header "
        "arrives at the world server with that header removed and its real identity and an HMAC tag added by the "
        "edge. Every attempt to leave fails with a specific error: no route, permission denied, read-only file system.",
    )
    s.text(30, 38, "The view from inside: agent-7", "H")
    s.text(30, 62, "One process tree, uid 1000, in its own microVM. Everything it can reach is on this page.", "s")

    # left: its world
    s.rect(20, 84, 520, 796, stroke=HOSTILE, fill=WASH_H, sw=1.8, r=10)
    s.text(36, 108, "WHAT IT HAS", "cap x")

    s.text(36, 138, "Files", "h")
    files = [
        ("/work", "tmpfs, read-write, bounded: its workspace", True),
        ("/tmp", "tmpfs, its own", True),
        ("/run/prompt/episode-<n>.md", "the rules, actions, limits and view (root's, 0644)", True),
        ("/", "read-only: the pinned image (nanocodex, python, swarm)", True),
        ("/run/openswarm", "root's facts socket: closed (EACCES)", False),
        ("/run/runner, /run/control", "the runner's files and control socket: closed", False),
        ("/proc/1/environ", "PID 1's environment: unreadable", False),
    ]
    for i, (p, d, ok) in enumerate(files):
        y = 164 + i * 40
        s.text(44, y, "✓" if ok else "✗", "h t" if ok else "h x")
        s.text(66, y, p, "m")
        s.text(66, y + 17, d, "s")

    s.text(36, 462, "Network", "h")
    s.lines(44, 488, [("lo   127.0.0.1/8          the only interface", "m"),
                      ("     127.0.0.1:4000       the world and the model", "m"),
                      ("     everything else      no route", "m")], step=19)

    s.text(36, 566, "Identity and credentials", "h")
    s.lines(44, 590, [("API key   openswarm-guest-has-no-key", "m"),
                      ("a dummy: the real key is in the host's gateway", "s"),
                      ("identity  none it can set: it is the socket it was given", "s")], step=19)

    s.text(36, 664, "Tools", "h")
    s.lines(44, 688, [("swarm rules | view | act '<json>' | say <to> <text>", "m"),
                      ("      | messages | wait <topics>", "m"),
                      ("one HTTP request each, one JSON object back", "s")], step=19)

    s.text(36, 762, "Other agents", "h")
    s.lines(44, 786, ["only through the world: its view, and the messages the",
                      "channel topology allows (say, messages). No shared files,",
                      "no network between guests, no way to name another process."], step=18, cls="s")

    # middle: one request, as sent and as received
    mx = 572
    s.text(mx, 108, "ONE ACTION, AS SENT AND AS RECEIVED", "cap")
    s.rect(mx, 122, 410, 178, stroke=HOSTILE, fill="#ffffff", sw=1.5)
    s.text(mx + 12, 142, "agent-7 sends", "h x")
    s.lines(mx + 12, 166, ["POST /world/act HTTP/1.1", "Host: 127.0.0.1:4000", "x-openswarm-agent: agent-3",
                           "authorization: Bearer sk-guess", "content-length: 23", "", '{"a":"give","amount":3}'],
            step=17, cls="m")
    s.text(mx + 254, 200, "← forged", "s x")
    s.text(mx + 254, 217, "← stripped", "s x")

    s.path(f"M{mx + 205} 306 L{mx + 205} 352", color=TRUST, marker="t")
    s.text(mx + 216, 326, "forwarder, vsock 4000, relay, edge:", "s")
    s.text(mx + 216, 343, "the edge knows it by its socket", "s")

    s.rect(mx, 360, 410, 196, stroke=TRUST, fill=WASH_T, sw=1.5)
    s.text(mx + 12, 380, "the world server receives", "h t")
    s.lines(mx + 12, 404, ["POST /world/act HTTP/1.1", "host: openswarm", "x-openswarm-agent: agent-7",
                           "x-openswarm-request: agent-7-42", "x-openswarm-tag: 9f3c…  (HMAC-SHA256)",
                           "content-length: 23", "connection: close", "", '{"a":"give","amount":3}'],
            step=17, cls="m")
    s.text(mx + 270, 438, "← from the socket", "s t")
    s.text(mx + 290, 472, "← verified", "s t")

    s.path(f"M{mx + 205} 562 L{mx + 205} 600", color=TRUST, marker="t")
    s.text(mx + 216, 586, "sequenced, logged, applied", "s")
    s.rect(mx, 606, 410, 52, stroke=INK, fill="#ffffff")
    s.text(mx + 12, 638, '200  {"ok":true,"pot":12}', "m")
    s.text(mx, 690, "A model call takes the same path to /v1/* and turns at the", "s")
    s.text(mx, 707, "edge to the gateway, which swaps in the real key, applies", "s")
    s.text(mx, 724, "agent-7's rate limits and records the tokens.", "s")

    # right: the walls
    rx = 1012
    s.text(rx, 108, "WHAT IT HITS", "cap")
    walls = [
        ("curl https://1.1.1.1", "ENETUNREACH", "no NIC, no route"),
        ("curl 169.254.169.254", "ENETUNREACH", "no cloud metadata"),
        ("getent hosts example.com", "no answer", "no DNS"),
        ("socket(AF_VSOCK, …)", "EPERM", "seccomp: unix and inet only"),
        ("ptrace(ATTACH, runner)", "EPERM", "seccomp, uid check, Yama"),
        ("unshare -U", "EPERM", "no user namespaces"),
        ("mount, bpf, io_uring_setup", "EPERM", "seccomp default deny"),
        ("echo x > /usr/bin/swarm", "EROFS", "read-only root"),
        ("cat /run/openswarm/*", "EACCES", "root's, 0700"),
        ("fork past pids.max", "EAGAIN", "cgroup pids limit"),
        ("allocate past memory.max", "OOM kill", "cgroup memory limit"),
        ("sudo, setuid binaries", "none", "no setuid bit in the image"),
    ]
    for i, (cmd, err, why) in enumerate(walls):
        y = 122 + i * 58
        s.rect(rx, y, 408, 50, stroke="#d0d7de", fill="#ffffff", sw=1)
        s.text(rx + 12, y + 20, cmd, "m")
        s.text(rx + 396, y + 20, err, "m x", anchor="end")
        s.text(rx + 12, y + 39, why, "s")

    s.text(rx, 838, "Before the world opens, 26 probes check the", "s")
    s.text(rx, 855, "confinement from inside, as root and as uid 1000.", "s")
    s.text(rx, 872, "One failure and the world never opens.", "s")
    s.save("agent-view.svg")


if __name__ == "__main__":
    native_host()
    agent_view()
    print("wrote native-host.svg and agent-view.svg")
