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
step is reported. The firmware's 1 A per output limit is lifted for the test
and put back afterwards (it also comes back on any reboot).

  power_test.py --max-amps 10                      steps up to 10 A in total
  power_test.py --max-amps 20 --steps 8 --hold 30

The current is an estimate: --ma-per-led (default 60 mA, three colours at
20 mA each at full white) times the LEDs lit. Real WS2812B often draw less;
a clamp meter on the supply lead tells the truth.
"""
import argparse, json, socket, subprocess, threading, time

from websockets.sync.client import connect

ECHO_PORT = 5000
HEARTBEAT_PORT = 5001
OUTPUTS_PER_CONTROLLER = 4
DEFAULT_BUDGET_MA = 1000


def find_controllers(seconds=3):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.bind(("0.0.0.0", HEARTBEAT_PORT))
    s.settimeout(0.5)
    found = set()
    end = time.time() + seconds
    while time.time() < end:
        try:
            _, (ip, _) = s.recvfrom(1500)
            found.add(ip)
        except socket.timeout:
            pass
    s.close()
    return sorted(found, key=lambda ip: tuple(int(p) for p in ip.split(".")))


def set_budget(ip, ma):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.settimeout(1)
    for _ in range(3):
        s.sendto(f"budget {ma}".encode(), (ip, ECHO_PORT))
        try:
            reply, _ = s.recvfrom(200)
            if reply.startswith(b"budget"):
                return reply.decode()
        except socket.timeout:
            pass
    raise RuntimeError(f"{ip} did not answer the budget command (firmware older than 0.5.0?)")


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
    ap.add_argument("--leds-per-output", type=int, default=288, help="LEDs on each output, all chained strips (default 288)")
    ap.add_argument("--outputs", type=int, help="outputs with LEDs (default: 4 per controller found)")
    ap.add_argument("--ma-per-led", type=float, default=60, help="current of one LED at full white (default 60)")
    ap.add_argument("--server", default="localhost:8080")
    a = ap.parse_args()

    controllers = find_controllers()
    if not controllers:
        raise SystemExit("no controllers found (no heartbeats on UDP 5001)")
    outputs = a.outputs or OUTPUTS_PER_CONTROLLER * len(controllers)
    leds = outputs * a.leds_per_output
    full_amps = leds * a.ma_per_led / 1000
    print(f"controllers: {', '.join(controllers)}; {outputs} outputs x {a.leds_per_output} LEDs = {leds} LEDs")
    print(f"all of them full white would draw about {full_amps:.1f} A")
    if a.max_amps > full_amps:
        print(f"--max-amps {a.max_amps} is more than full white; stopping at {full_amps:.1f} A")
        a.max_amps = full_amps

    subprocess.run(["systemctl", "--user", "stop", "demo-cycle"], check=False)
    watch = Watch(controllers)
    watch.start()
    try:
        for ip in controllers:
            print(f"{ip}: {set_budget(ip, 0)} (no limit for the test)")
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
                print(f"step {step}/{a.steps}: {real:.1f} A in total ({real / outputs:.2f} A per output), "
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
            try:
                set_budget(ip, DEFAULT_BUDGET_MA)
            except Exception as e:
                print(f"{ip}: could not restore the budget ({e}); a reboot restores it")
        subprocess.run(["systemctl", "--user", "start", "demo-cycle"], check=False)
        print(f"budget back to {DEFAULT_BUDGET_MA} mA per output; demo loop restarted")


if __name__ == "__main__":
    main()
