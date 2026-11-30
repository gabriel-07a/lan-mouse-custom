#!/usr/bin/env python3
"""Summarise Lan Mouse connection logs from one or both PCs.

Usage:
  scripts/analyze-connection-log.py FILE [FILE ...] [--since MINUTES] [--all]

Each FILE is a connection log (connection.jsonl) or a diagnostic report /
fetched peer report (lan-mouse-report-*.txt, lan-mouse-peer-*.txt): the JSON
lines inside are picked out, so the report pair from "Collect logs" can be
passed as is.

For every hand-off it prints the receiver side (when the input arrived) next
to the controller side of the other PC (when the OS delivered the motion and
when it was sent), matched by the Enter serial and the time, and says where a
stall came from:

  hand paused    the controller's OS delivered no motion either
  sender stall   the motion was captured but sent late (busy sender)
  network        captured and sent on time, arrived late
"""

import argparse
import json
import sys
import time


def records(path):
    with open(path, encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.strip()
            if not (line.startswith("{") and '"kind"' in line):
                continue
            try:
                rec = json.loads(line)
            except json.JSONDecodeError:
                continue
            rec["_file"] = path
            yield rec


def fmt_ms(us):
    return "-" if us is None else f"{us / 1000:.1f}"


def gaps(stats):
    worst = stats.get("worst_gaps_ms") or []
    return ", ".join(f"{w['gap']}ms@{w['at']}" for w in worst[:4]) or "-"


def gap_cause(worst):
    """Why one gap of the controller's capture happened, from its details."""
    gap, src, burst = worst.get("gap", 0), worst.get("src"), worst.get("burst", 0)
    before, jump = worst.get("before"), worst.get("jump", 0)
    if src is not None and src < gap * 0.5:
        return f"the input existed but waited {gap - src} ms (busy capture/service thread)"
    if burst >= 3:
        return "held back and released in a burst (busy thread)"
    if before is not None and before >= 0.5 and jump >= 10:
        return "cut in the middle of a fast move, then a jump (mouse radio dropout)"
    if before is not None and before < 0.3 and jump <= 3:
        return ("slow, fine movement: the mouse reports only when it moves a count, "
                "so reports come far apart (not a stall)")
    return "nothing came from the mouse (slow movement or radio dropout)"


def verdict(receiver, controller):
    if not receiver.get("slow"):
        return "ok"
    if controller is None:
        return "stall (no controller log to tell why)"
    capture, send = controller.get("capture", {}), controller.get("send", {})
    worst = receiver.get("gap_max_us", 0)
    hook = controller.get("hook_to_service_us") or {}
    if hook.get("max", 0) >= worst * 0.5:
        return f"sender stall: motion waited up to {hook['max'] / 1000:.0f} ms between the OS hook and the service"
    if controller.get("os_queue_max_ms", 0) * 1000 >= worst * 0.5:
        return f"sender stall: input waited {controller['os_queue_max_ms']} ms in the OS queue (capture thread busy)"
    if capture.get("gap_max_us", 0) >= worst * 0.8:
        top = (capture.get("worst_gaps_ms") or [{}])[0]
        return "at the source: " + gap_cause(top)
    if send.get("gap_max_us", 0) >= worst * 0.8:
        return "sender stall (captured, sent late)"
    return "network (captured and sent on time, arrived late)"


def worst_details(stats):
    out = []
    for w in (stats.get("worst_gaps_ms") or [])[:3]:
        bits = [f"{w['gap']}ms@{w['at']}"]
        if w.get("src") is not None:
            bits.append(f"src {w['src']}")
        if w.get("burst"):
            bits.append(f"burst {w['burst']}")
        if w.get("before") is not None:
            bits.append(f"before {w['before']}px/ms")
        if "jump" in w:
            bits.append(f"jump {w['jump']}px")
        out.append(" ".join(bits))
    return "; ".join(out) or "-"


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("files", nargs="+")
    parser.add_argument("--since", type=float, help="only the last N minutes")
    parser.add_argument("--all", action="store_true", help="list smooth hand-offs too")
    args = parser.parse_args()

    recs = [r for path in args.files for r in records(path)]
    if args.since:
        cutoff = (time.time() - args.since * 60) * 1e6
        recs = [r for r in recs if r.get("ts_us", 0) >= cutoff]
    recs.sort(key=lambda r: r.get("ts_us", 0))
    if not recs:
        sys.exit("no connection log records found")

    receivers = [r for r in recs if r["kind"] == "handoff.receiver"]
    controllers = [r for r in recs if r["kind"] == "handoff.controller"]

    def controller_for(rec):
        # same serial, written within a few seconds of each other (the
        # summaries are written when each side's window closes)
        best = None
        for c in controllers:
            if c["_file"] == rec["_file"]:
                continue
            if rec.get("serial") is not None and c.get("serial") not in (None, rec.get("serial")):
                continue
            dt = abs(c["ts_us"] - rec["ts_us"])
            if dt < 10e6 and (best is None or dt < abs(best["ts_us"] - rec["ts_us"])):
                best = c
        return best

    spikes = [r for r in recs if r["kind"] == "rtt.spike"]
    slow = [r for r in receivers if r.get("slow")]
    print(f"{len(receivers)} hand-offs received, {len(slow)} with stalls "
          f"({100 * len(slow) / max(1, len(receivers)):.0f}%); "
          f"{len(controllers)} sent")
    print()
    for rec in receivers if args.all else slow:
        ctrl = controller_for(rec)
        print(f"{rec['ts']}  from {rec.get('peer')}  serial {rec.get('serial')}  "
              f"first input {fmt_ms(rec.get('first_input_us'))} ms")
        print(f"  received : {rec.get('events')} inputs, gap p50 {fmt_ms(rec.get('gap_p50_us'))} "
              f"p99 {fmt_ms(rec.get('gap_p99_us'))} max {fmt_ms(rec.get('gap_max_us'))} ms; "
              f"worst {gaps(rec)}; inject max {rec.get('work_max_us')} µs")
        if ctrl:
            cap, snd = ctrl.get("capture", {}), ctrl.get("send", {})
            print(f"  captured : {cap.get('events')} OS events, gap max {fmt_ms(cap.get('gap_max_us'))} ms; "
                  f"worst {worst_details(cap)}")
            hook = ctrl.get("hook_to_service_us")
            if hook:
                print(f"  windows  : hook->service p50 {fmt_ms(hook.get('p50'))} max {fmt_ms(hook.get('max'))} ms; "
                      f"OS queue max {ctrl.get('os_queue_max_ms')} ms")
            print(f"  sent     : {snd.get('events')} packets, gap max {fmt_ms(snd.get('gap_max_us'))} ms; "
                  f"send max {snd.get('work_max_us')} µs; Enter->Ack {fmt_ms(ctrl.get('enter_ack_us'))} ms")
        near = [r for r in spikes if -4e6 <= r["ts_us"] - rec["ts_us"] <= 1e6]
        if near:
            print(f"  rtt      : {len(near)} slow round trips around it, worst "
                  f"{max(r['rtt_ms'] for r in near)} ms (the network: the cursor lags)")
        print(f"  verdict  : {verdict(rec, ctrl)}")
        print()

    links = [r for r in recs if r["kind"] == "link"]
    if links:
        print("link snapshots (latest per peer):")
        latest = {}
        for r in links:
            latest[(r["_file"], r.get("peer"))] = r
        for r in latest.values():
            lat = r.get("latency") or {}
            print(f"  {r['ts']}  {r.get('peer')}: rtt {r.get('rtt_ms')} ms, "
                  f"probe p50 {fmt_ms(lat.get('rtt_p50_us'))} p99 {fmt_ms(lat.get('rtt_p99_us'))} ms, "
                  f"loss {lat.get('probe_loss_permille')}‰, input gap p99 {fmt_ms(lat.get('recv_gap_p99_us'))} ms")
    hosts = [r for r in recs if r["kind"] == "host"]
    if hosts:
        print("networks (latest per log):")
        latest = {}
        for r in hosts:
            latest[r["_file"]] = r
        for path, r in latest.items():
            print(f"  {path}: wifi {json.dumps(r.get('wifi'))}; {r.get('tuning')}")
    if spikes:
        print("round trips over 15 ms (rtt.spike):")
        by_file = {}
        for r in spikes:
            by_file.setdefault(r["_file"], []).append(r["rtt_ms"])
        for path, rtts in by_file.items():
            rtts.sort()
            print(f"  {path}: {len(rtts)}, median {rtts[len(rtts) // 2]} ms, worst {rtts[-1]} ms")
    stalls = [r for r in recs if r["kind"] == "loop.stall"]
    if stalls:
        by_file = {}
        for r in stalls:
            by_file.setdefault(r["_file"], []).append(r["late_ms"])
        print("service event-loop stalls (>= 50 ms):")
        for path, lates in by_file.items():
            print(f"  {path}: {len(lates)}, worst {max(lates)} ms")
    events = [r for r in recs if r["kind"] in ("clock.jump", "backend.restart", "link.down")]
    if events:
        print("events:")
        for r in events[-20:]:
            extra = {k: v for k, v in r.items() if k not in ("ts", "ts_us", "kind", "_file")}
            print(f"  {r['ts']}  {r['kind']}  {json.dumps(extra)}")


if __name__ == "__main__":
    main()
