#!/usr/bin/env python3
"""Power test for the LED chains: is the supply good enough?

Runs on the Pi, with the display server running (simulator --with-leds or the
LED service). Lights every pipe that has a controller output white, in steps
of rising total current up to --max-amps, holding each step so you can watch
and measure:

  - the colour at the far end of each chain: white turning yellow or red
    means the voltage is sagging there,
  - the supply voltage, with a multimeter at the LEDs' far end if you can,
  - flicker, and the supply or wires getting warm.

The controllers' heartbeats are watched throughout; if one resets or goes
silent (typical when the supply collapses) the LEDs go dark at once and the
step is reported. The firmware's power limits (per output, and for the whole
supply) are lifted for the test and put back afterwards (a reboot also
restores them).

  power_test.py --max-amps 10                      steps up to 10 A in total
  power_test.py --max-amps 20 --steps 8 --hold 30

The current is an estimate of the LEDs' light: --ma-per-led (default 5 mA,
measured on the pipes' 12 V strips at full white) times the LEDs lit, on top
of the idle current (about 1.2 mA per LED and 0.2 A per controller, drawn
even when dark). 5 V WS2812B draw about 60 mA per LED. A clamp meter on the
supply lead tells the truth.

  power_test.py --max-amps 5 --leds-per-output 288,288,144,144
"""
import argparse, json, socket, subprocess, threading, time

from websockets.sync.client import connect

ECHO_PORT = 5000
HEARTBEAT_PORT = 5001
OUTPUTS_PER_CONTROLLER = 4
# Firmware defaults, restored if the old limits are unknown: per output, and in total
DEFAULTS = {"budget": 2000, "total": 6000}


def find_controllers(seconds=3):
    """{ip: {"budget": mA, "total": mA} as its heartbeat reports them}, sorted by address"""
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("0.0.0.0", HEARTBEAT_PORT))
    s.settimeout(0.5)
    found = {}
    end = time.time() + seconds
    while time.time() < end:
        try:
            data, (ip, _) = s.recvfrom(1500)
            words = data.decode(errors="replace").split()
            limits = {}
            for name in DEFAULTS:
                try:
                    limits[name] = int(words[words.index(name) + 1].removesuffix("mA"))
                except (ValueError, IndexError):
                    pass
            found[ip] = limits
        except socket.timeout:
            pass
    s.close()
    return dict(sorted(found.items(), key=lambda kv: tuple(int(p) for p in kv[0].split("."))))


def set_limit(ip, name, ma):
    """name: "budget" (per output) or "total" (whole supply); 0 = no limit"""
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.settimeout(1)
    for _ in range(3):
        s.sendto(f"{name} {ma}".encode(), (ip, ECHO_PORT))
        try:
            reply, _ = s.recvfrom(200)
            if reply.startswith(name.encode()):
                return reply.decode()
        except socket.timeout:
            pass
    raise RuntimeError(f"{ip} did not answer the {name} command (firmware too old?)")


class Watch(threading.Thread):
    """Notices a controller resetting (uptime going back) or going silent."""

    def __init__(self, controllers):
        super().__init__(daemon=True)
        self.last = {ip: (time.time(), None) for ip in controllers}
        self.problem = None
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.sock.bind(("0.0.0.0", HEARTBEAT_PORT))
        self.sock.settimeout(0.5)

    def run(self):
        while True:
            try:
                data, (ip, _) = self.sock.recvfrom(1500)
                words = data.decode(errors="replace").split()
                uptime = int(words[words.index("uptime") + 1].rstrip("s"))
                _, before = self.last.get(ip, (0, None))
                if before is not None and uptime < before:
                    self.problem = f"{ip} reset (uptime {before}s -> {uptime}s)"
                self.last[ip] = (time.time(), uptime)
            except socket.timeout:
                pass
            except (ValueError, IndexError):
                continue
            for ip, (seen, _) in self.last.items():
                if time.time() - seen > 5:
                    self.problem = f"{ip} silent for {time.time() - seen:.0f} s"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--max-amps", type=float, required=True, help="highest total current to try, A")
    ap.add_argument("--steps", type=int, default=6, help="steps up to --max-amps (default 6)")
    ap.add_argument("--hold", type=float, default=15, help="seconds per step (default 15)")
    ap.add_argument("--leds-per-output", default="288",
                    help="LEDs on each output, all chained strips: one number for all, or a list "
                         "per output in order, e.g. 288,288,144,144 (default 288)")
    ap.add_argument("--outputs", type=int, help="outputs with LEDs (default: 4 per controller found)")
    ap.add_argument("--ma-per-led", type=float, default=5,
                    help="light current of one LED at full white, mA (default 5: the pipes' 12 V strips)")
    ap.add_argument("--server", default="localhost:8080")
    a = ap.parse_args()

    limits = find_controllers()
    controllers = list(limits)
    if not controllers:
        raise SystemExit("no controllers found (no heartbeats on UDP 5001)")
    per_output = [int(n) for n in a.leds_per_output.split(",")]
    outputs = a.outputs or (len(per_output) if len(per_output) > 1 else OUTPUTS_PER_CONTROLLER * len(controllers))
    if len(per_output) == 1:
        per_output *= outputs
    if len(per_output) != outputs:
        raise SystemExit(f"--leds-per-output lists {len(per_output)} outputs, but there are {outputs}")
    leds = sum(per_output)
    full_amps = leds * a.ma_per_led / 1000
    print(f"controllers: {', '.join(controllers)}; {outputs} outputs, LEDs {'+'.join(map(str, per_output))} = {leds}")
    print(f"all of them full white would draw about {full_amps:.1f} A of light, on top of the idle current")
    if a.max_amps > full_amps:
        print(f"--max-amps {a.max_amps} is more than full white; stopping at {full_amps:.1f} A")
        a.max_amps = full_amps

    subprocess.run(["systemctl", "--user", "stop", "demo-cycle"], check=False)
    watch = Watch(controllers)
    watch.start()
    try:
        for ip in controllers:
            for name in DEFAULTS:
                print(f"{ip}: {set_limit(ip, name, 0)} (no limit for the test)")
        with connect(f"ws://{a.server}/ws") as ws:
            w = json.loads(ws.recv())
            W, H = w["display"]["width"], w["display"]["height"]
            ws.send(json.dumps({"type": "hello", "name": "Power test"}))
            lit = min(outputs, W)

            def show(level, seconds):
                """White at `level` on the lit pipes for `seconds`; False if a controller failed"""
                frame = bytearray(W * H * 3)
                for y in range(H):
                    for x in range(lit):
                        p = (y * W + x) * 3
                        frame[p:p + 3] = bytes((level, level, level))
                frame = bytes(frame)
                end = time.time() + seconds
                for raw in ws:
                    if watch.problem:
                        return False
                    if json.loads(raw).get("type") == "tick":
                        ws.send(frame)
                    if time.time() >= end:
                        return True

            show(0, 2)
            for step in range(1, a.steps + 1):
                amps = a.max_amps * step / a.steps
                level = min(255, round(amps / full_amps * 255))
                real = full_amps * level / 255
                print(f"step {step}/{a.steps}: {real:.1f} A of light in total, "
                      f"white at {level}/255, {a.hold:.0f} s ...", flush=True)
                if not show(level, a.hold):
                    show(0, 1)
                    print(f"FAILED at {real:.1f} A: {watch.problem}")
                    print("The supply (or its wiring) cannot hold this; stay well below it.")
                    break
            else:
                print(f"passed: {a.max_amps:.1f} A in total with the controllers running steadily.")
                print("Check the far ends stayed white and nothing got hot before trusting it.")
            show(0, 1)
    finally:
        for ip in controllers:
            for name, default in DEFAULTS.items():
                before = limits[ip].get(name, default)
                try:
                    print(f"{ip}: {set_limit(ip, name, before)} again")
                except Exception as e:
                    print(f"{ip}: could not restore the {name} limit ({e}); a reboot restores the default")
        subprocess.run(["systemctl", "--user", "start", "demo-cycle"], check=False)
        print("demo loop restarted")


if __name__ == "__main__":
    main()
