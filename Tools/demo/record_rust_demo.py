#!/usr/bin/env python3
"""Record the demo video of the Rust platform.

Starts the whole platform exactly as scripts/rust-platform-demo.sh does (execution management
launching every process from a manifest), drives the web console in Chrome with captions, asserts the
outcome of every step, and writes doc/img/rust-platform-demo.mp4 (and a GIF with --gif).

    cargo build --release --workspace
    python3 -I Tools/demo/record_rust_demo.py --out doc/img --gif

Needs: playwright (Python) with a Chrome/Chromium binary, and ffmpeg.
Ports: 8080 (console), 8888 (update server), 13400 (DoIP), 13500-13501/udp (virtual CAN) on 127.0.0.1.
"""

import argparse
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

from playwright.sync_api import sync_playwright

REPO = Path(__file__).resolve().parents[2]
BIN = REPO / "target" / "release"
CONSOLE = "http://127.0.0.1:8080"

CAPTION_JS = """
(t) => { let c = document.getElementById('demo-caption');
  if (!c) { c = document.createElement('div'); c.id = 'demo-caption';
    c.style.cssText = 'position:fixed;left:50%;bottom:22px;transform:translateX(-50%);max-width:1100px;' +
      'background:rgba(17,24,39,.92);color:#fff;padding:12px 20px;border-radius:10px;font:600 18px/1.4 system-ui;' +
      'box-shadow:0 6px 24px rgba(0,0,0,.3);z-index:9999;text-align:center';
    document.body.appendChild(c); }
  c.textContent = t; }
"""


class Fail(Exception):
    pass


class Demo:
    def __init__(self, page, run_dir):
        self.page = page
        self.run = run_dir

    def caption(self, text, hold=2.5):
        self.page.evaluate(CAPTION_JS, text)
        self.page.wait_for_timeout(int(hold * 1000))

    def wait_text(self, selector, text, timeout=30):
        try:
            self.page.wait_for_function(
                "([s, t]) => (document.querySelector(s)?.innerText || '').includes(t)",
                arg=[selector, text], timeout=int(timeout * 1000))
        except Exception as e:
            raise Fail(f"`{text}` did not appear in {selector}: {e}") from None

    def scroll_to(self, selector):
        self.page.locator(selector).scroll_into_view_if_needed()
        self.page.wait_for_timeout(400)

    def apctl(self, *args):
        out = subprocess.run([str(BIN / "apctl"), *args], cwd=self.run, capture_output=True, text=True)
        if out.returncode != 0:
            raise Fail(f"apctl {' '.join(args)}: {out.stderr.strip()}")
        return out.stdout.strip()


def step_overview(d):
    d.wait_text("#em", "dashboard")
    d.caption("Rust Adaptive Platform: execution management started every process from the manifest", 4)
    d.caption("State management, health management, UCM, a DoIP/CAN ECU, the radar service and this console run as separate processes", 4.5)


def step_update(d):
    d.scroll_to("#ucm")
    d.caption("Software update: UCM has nothing installed. FG_1 on starts the OTA client", 3)
    d.page.locator("#em button[onclick*='fg=FG_1&mode=on']").click()
    d.wait_text("#em", "ota")
    d.wait_text("#ucm", "1.0.0", 40)
    d.caption("The OTA client downloaded radar_app 1.0.0; UCM checked its Ed25519 signature and installed it", 4)
    d.apctl("pkg", "build", "--name", "radar_app", "--version", "1.1.0", "--fg", "FG_2",
            "--key", "signer.seed", "--out", "cloud/radar_app-1.1.0.apkg", "build/radar_app")
    d.caption("A signed radar_app 1.1.0 is published on the update server...", 2)
    d.wait_text("#ucm", "1.1.0", 40)
    d.caption("...and installed into the inactive A/B slot, activated and committed", 4)


def step_recovery(d):
    d.scroll_to("#em")
    d.caption("FG_2 on starts a process that reports checkpoints to the health management daemon ap-phm", 3.5)
    d.page.locator("#em button[onclick*='fg=FG_2&mode=on']").click()
    d.scroll_to("#phm")
    d.wait_text("#phm", "worker_alive (ap-phm)", 20)
    d.caption("The console lists the daemon's supervision of the new process; after 1.5 s the process hangs", 3.5)
    d.scroll_to("#log")
    d.wait_text("#log", "supervision worker_alive of supervised expired", 20)
    d.caption("ap-phm sees its alive supervision expire and asks state management to restart FG_2", 4)
    d.wait_text("#log", "exhausted", 40)
    d.caption("After three restarts the recovery budget is spent: state management switches FG_2 off", 5)


def step_phm(d):
    d.scroll_to("#phm")
    d.caption("Health management in the console: a heartbeat under alive supervision", 2.5)
    d.page.get_by_role("button", name="Stop heartbeat").click()
    d.wait_text("#phm", "expired", 15)
    d.caption("Heartbeat stopped: two missed cycles are tolerated, the third expires the supervision", 4)
    d.page.get_by_role("button", name="Restart").click()
    d.wait_text("#phm", "ok")


def uds(d, request, expect, caption):
    d.page.fill("#uds", request)
    d.page.get_by_role("button", name="Send").click()
    d.wait_text("#udsout", expect)
    d.caption(caption, 3)


def step_diag(d):
    d.scroll_to("#uds")
    uds(d, "22F190", "62f190", "Diagnostics: ReadDataByIdentifier F190 returns the VIN")
    uds(d, "2E01001234", "7f2e7f", "Writing in the default session is refused (NRC 0x7F)")
    uds(d, "1003", "5003", "Switch to the extended session")
    uds(d, "2E01001234", "6e0100", "Now the write succeeds; the stored DTCs are listed below")


def step_security(d):
    d.scroll_to("#fwcard")
    d.page.get_by_role("button", name="Telnet attempt").click()
    d.wait_text("#fwout", "rejected by rule telnet")
    d.caption("Firewall: telnet from outside is rejected by a rule that also reports a security event", 3.5)
    d.page.get_by_role("button", name="Port scan").click()
    d.wait_text("#fwout", "20 of 20")
    d.caption("A port scan: twenty packets dropped by the default policy, each one a security event", 3.5)
    d.scroll_to("#idsmcard")
    d.wait_text("#qsev", "FW_PACKET_DROPPED", 10)
    d.caption("IdsM: one second of drops is aggregated into a single qualified event; telnet keeps its context", 4.5)
    d.scroll_to("#fwcard")
    d.page.get_by_role("button", name="Workshop rules").click()
    d.page.get_by_role("button", name="DoIP").click()
    d.wait_text("#fwout", "accepted by rule doip")
    d.caption("In the Workshop machine state another rule set opens the DoIP port (nftables script below)", 4)
    d.page.get_by_role("button", name="Running rules").click()


def step_rds(d):
    d.scroll_to("#rdscard")
    d.wait_text("#rds", "MB/s")
    d.caption("Raw data stream: a simulated lidar streams 32 KiB frames at 20 Hz over ap-rds", 3.5)
    d.page.get_by_role("button", name="Inject a corrupted frame").click()
    d.wait_text("#qsev", "RDS_INTEGRITY", 10)
    d.caption("A corrupted frame fails its CRC and is reported to IdsM as an RDS_INTEGRITY event", 4)


def step_canids(d):
    d.scroll_to("#cancard")
    d.wait_text("#can", "normal", 15)
    d.caption("CAN intrusion detection: the paper's self-supervised Transformer scores the vehicle bus, no attack labels", 4.5)
    d.page.get_by_role("button", name="Gear spoofing").click()
    d.wait_text("#can", "ANOMALY", 10)
    d.caption("Gear spoofing: forged transmission frames push the window score far over the threshold", 4)
    d.wait_text("#qsev", "CAN_ANOMALY", 10)
    d.caption("Each second of alarms becomes one qualified CAN_ANOMALY event in IdsM", 3)
    d.wait_text("#can", "normal", 15)
    d.page.get_by_role("button", name="Masquerade").click()
    d.wait_text("#can", "masquerade", 5)
    d.caption("A masquerade replaces the real gear frames and keeps their timing: the untrained encoder misses it", 4.5)
    d.caption("That is the case the paper pre-trains for; export a pre-trained model with Tools/canids/export_model.py", 4)


def step_nm(d):
    d.scroll_to("#nm")
    d.page.locator("#nm button[onclick*='request?node=2']").click()
    d.wait_text("#nm", "RepeatMessage")
    d.caption("Network management: node 2 requests the bus, its NM PDUs wake nodes 1 and 3", 4)
    d.page.locator("#nm button[onclick*='release?node=2']").click()


def step_keys(d):
    d.scroll_to("#keys")
    d.page.locator("#keys button").first.click()
    d.wait_text("#keys", "loaded")
    d.caption("Key slots: an Ed25519 key generated in a slot, persisted sealed and bound to its policy", 3.5)
    d.page.fill("#pk", "driver_profile")
    d.page.fill("#pv", "sport")
    d.page.get_by_role("button", name="Store").click()
    d.wait_text("#per", "driver_profile")
    d.caption("Persistency: key-value storage with CRC, atomic writes and backup recovery", 3)


def step_final(d):
    d.page.evaluate("window.scrollTo(0, 0)")
    d.caption("Time sync follows a 50 ppm fast grandmaster: slewed, never stepping backwards", 3.5)
    d.caption("21 crates, safe Rust, no dependencies: github.com/ahmed192a/Adaptive-Platform (rust/rewrite)", 4)


STEPS = [step_overview, step_update, step_recovery, step_phm, step_diag, step_security, step_canids, step_rds,
         step_nm, step_keys, step_final]


def make_media(src_webm, out_dir, gif):
    ffmpeg = shutil.which("ffmpeg") or sys.exit("ffmpeg not found")
    mp4 = out_dir / "rust-platform-demo.mp4"
    tmp = out_dir / "rust-platform-demo.tmp.mp4"
    subprocess.run([ffmpeg, "-y", "-loglevel", "error", "-i", str(src_webm), "-r", "30", "-c:v", "libx264",
                    "-preset", "veryfast", "-crf", "23", "-pix_fmt", "yuv420p", "-movflags", "+faststart", str(tmp)],
                   check=True)
    tmp.replace(mp4)
    print(f"wrote {mp4} ({mp4.stat().st_size // 1024} KiB)")
    if gif:
        out = out_dir / "rust-platform-demo.gif"
        vf = "fps=6,scale=960:-1:flags=lanczos,split[a][b];[a]palettegen=max_colors=96[p];[b][p]paletteuse=dither=bayer"
        subprocess.run([ffmpeg, "-y", "-loglevel", "error", "-i", str(mp4), "-filter_complex", vf, "-loop", "0",
                        str(out)], check=True)
        print(f"wrote {out} ({out.stat().st_size // 1024} KiB)")


def wait_http(url, timeout=30):
    end = time.time() + timeout
    while time.time() < end:
        try:
            urllib.request.urlopen(url, timeout=1).read()
            return
        except Exception:
            time.sleep(0.2)
    raise Fail(f"{url} did not come up")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--out", default=str(REPO / "doc" / "img"))
    ap.add_argument("--gif", action="store_true")
    ap.add_argument("--chrome", default=shutil.which("google-chrome") or shutil.which("chromium"))
    a = ap.parse_args()

    run = Path(tempfile.mkdtemp(prefix="ap-rust-demo-"))
    env = dict(os.environ, PREPARE_ONLY="1", SKIP_BUILD="1")
    subprocess.run([str(REPO / "scripts" / "rust-platform-demo.sh"), str(run)], env=env, check=True,
                   stdout=subprocess.DEVNULL)
    procs = [
        subprocess.Popen([str(BIN / "ap-cloud"), "--dir", "cloud", "--bind", "127.0.0.1:8888"], cwd=run,
                         stdout=open(run / "cloud.log", "w"), stderr=subprocess.STDOUT),
        subprocess.Popen([str(BIN / "ap-em"), "--root", str(run), "--manifests", "manifests", "--control", "em.sock",
                          "--autostart"], cwd=run, stdin=subprocess.DEVNULL,
                         stdout=open(run / "em.log", "w"), stderr=subprocess.STDOUT),
    ]
    vdir = Path(tempfile.mkdtemp(prefix="ap-rust-video-"))
    out_dir = Path(a.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    ok = False
    try:
        wait_http(CONSOLE + "/api/status")
        with sync_playwright() as p:
            browser = p.chromium.launch(executable_path=a.chrome, args=["--no-sandbox"])
            ctx = browser.new_context(viewport={"width": 1440, "height": 900}, record_video_dir=str(vdir),
                                      record_video_size={"width": 1440, "height": 900})
            page = ctx.new_page()
            page.goto(CONSOLE)
            page.wait_for_timeout(1500)
            d = Demo(page, run)
            for step in STEPS:
                print(f"- {step.__name__}")
                step(d)
            page.screenshot(path=str(out_dir / "rust-dashboard.png"), full_page=True)
            ctx.close()
            browser.close()
        ok = True
    finally:
        subprocess.run([str(BIN / "apctl"), "em", "set", "MachineFG", "off", "--control", "em.sock"], cwd=run,
                       capture_output=True)
        cloud, em = procs
        try:
            em.wait(timeout=15)
        except subprocess.TimeoutExpired:
            em.send_signal(signal.SIGTERM)
        cloud.terminate()
        if not ok:
            print(f"platform logs: {run}", file=sys.stderr)
    videos = sorted(vdir.glob("*.webm"))
    if not videos:
        raise Fail("no video was recorded")
    make_media(videos[-1], out_dir, a.gif)


if __name__ == "__main__":
    try:
        main()
    except Fail as e:
        sys.exit(f"demo failed: {e}")
