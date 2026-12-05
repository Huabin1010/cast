#!/usr/bin/env python3
"""假的 Miracast 手机(WFD 源),用来在没有手机的情况下测试 cast-hub 的 Miracast 显示端。

它在 127.0.0.1:7236 开 RTSP 服务，按 Wi-Fi Display 规范走 M1~M7 协商，
然后把测试画面(彩色小球 + 440Hz 提示音)以 RTP/MPEG-TS 推给显示端;
期间发心跳，最后发 TEARDOWN 结束。每一步打印 PASS/FAIL,退出码 0 表示全部通过。

用法: fake-wfd-source.py [--port 7236] [--duration 12] [--audio aac|lpcm]
配合: cast-hub test-peer 127.0.0.1 7236
"""
import argparse
import socket
import subprocess
import sys
import time

ap = argparse.ArgumentParser()
ap.add_argument("--port", type=int, default=7236)
ap.add_argument("--duration", type=float, default=12)
ap.add_argument("--audio", choices=["aac", "lpcm"], default="aac")
ap.add_argument("--accept-timeout", type=float, default=20)
args = ap.parse_args()

results = []


def check(name, ok, detail=""):
    results.append(ok)
    print(f"{'PASS' if ok else 'FAIL'}  {name}{('  ' + detail) if detail else ''}", flush=True)
    return ok


class Conn:
    def __init__(self, s):
        self.s, self.buf, self.cseq = s, b"", 0

    def read(self, timeout=5):
        self.s.settimeout(timeout)
        while True:
            end = self.buf.find(b"\r\n\r\n")
            if end >= 0:
                lines = self.buf[:end].decode().split("\r\n")
                h = {}
                for l in lines[1:]:
                    if ":" in l:
                        k, v = l.split(":", 1)
                        h[k.strip().lower()] = v.strip()
                n = int(h.get("content-length", "0"))
                if len(self.buf) >= end + 4 + n:
                    body = self.buf[end + 4:end + 4 + n].decode()
                    self.buf = self.buf[end + 4 + n:]
                    return lines[0], h, body
            d = self.s.recv(65536)
            if not d:
                raise ConnectionError("sink closed")
            self.buf += d

    def send(self, first, headers=None, body=""):
        msg = first + "\r\n" + "".join(f"{k}: {v}\r\n" for k, v in (headers or {}).items())
        if body:
            msg += f"Content-Type: text/parameters\r\nContent-Length: {len(body.encode())}\r\n"
        self.s.sendall((msg + "\r\n" + body).encode())

    def request(self, method, url, headers=None, body=""):
        self.cseq += 1
        self.send(f"{method} {url} RTSP/1.0", {"CSeq": self.cseq, **(headers or {})}, body)
        return str(self.cseq)

    def reply(self, cseq, headers=None):
        self.send("RTSP/1.0 200 OK", {"CSeq": cseq, **(headers or {})})

    def expect_reply(self, cseq, timeout=5):
        """等对某个请求的回复，期间顺便回复显示端发来的请求。"""
        end = time.time() + timeout
        while time.time() < end:
            first, h, body = self.read(max(0.1, end - time.time()))
            if first.startswith("RTSP/"):
                if h.get("cseq") == cseq:
                    return first, h, body
                continue
            self.handle_sink_request(first, h, body)
        raise TimeoutError(f"no reply to CSeq {cseq}")

    def handle_sink_request(self, first, h, body):
        method = first.split()[0]
        if method == "OPTIONS":
            self.reply(h["cseq"], {"Public": "org.wfa.wfd1.0, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER"})
        elif method == "SETUP":
            self.sink_setup = h
            self.reply(h["cseq"], {"Session": "12345678;timeout=30",
                                   "Transport": h.get("transport", "") + ";server_port=19000-19001"})
        elif method == "PLAY":
            self.sink_play = True
            self.reply(h["cseq"], {"Session": "12345678", "Range": "npt=now-"})
        elif method == "TEARDOWN":
            self.sink_teardown = True
            self.reply(h["cseq"], {"Session": "12345678"})
        else:  # SET_PARAMETER(wfd_idr_request 等)
            if "wfd_idr_request" in body:
                self.idr_requests = getattr(self, "idr_requests", 0) + 1
            self.reply(h["cseq"], {"Session": "12345678"})


srv = socket.socket()
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", args.port))
srv.listen(1)
srv.settimeout(args.accept_timeout)
print(f"fake WFD source listening on 127.0.0.1:{args.port}", flush=True)
try:
    s, addr = srv.accept()
except socket.timeout:
    check("显示端连上 RTSP", False, "超时")
    sys.exit(1)
check("显示端连上 RTSP", True, f"{addr[0]}")
c = Conn(s)
url = "rtsp://127.0.0.1/wfd1.0/streamid=0"
streamer = None
try:
    # M1
    first, h, _ = c.expect_reply(c.request("OPTIONS", "*", {"Require": "org.wfa.wfd1.0"}))
    check("M1 OPTIONS 回复", "200" in first and "org.wfa.wfd1.0" in h.get("public", ""), h.get("public", ""))
    # M2:显示端主动发 OPTIONS
    first, h, body = c.read()
    ok = first.startswith("OPTIONS")
    c.handle_sink_request(first, h, body)
    check("M2 显示端 OPTIONS", ok)
    # M3
    q = ("wfd_video_formats\r\nwfd_audio_codecs\r\nwfd_client_rtp_ports\r\n"
         "wfd_content_protection\r\nwfd_uibc_capability\r\n")
    first, h, body = c.expect_reply(c.request("GET_PARAMETER", "rtsp://localhost/wfd1.0", None, q))
    p = dict(l.split(":", 1) for l in body.strip().splitlines() if ":" in l)
    p = {k.strip(): v.strip() for k, v in p.items()}
    check("M3 能力查询", "wfd_video_formats" in p and "wfd_audio_codecs" in p and "wfd_client_rtp_ports" in p,
          "; ".join(f"{k}={v}" for k, v in p.items()))
    rtp_port = int(p.get("wfd_client_rtp_ports", "x 1028").split()[1])
    want = "AAC 00000001 00" if args.audio == "aac" else "LPCM 00000002 00"
    check(f"显示端支持 {args.audio.upper()}", args.audio.upper() in p.get("wfd_audio_codecs", ""))
    # M4
    m4 = ("wfd_video_formats: 00 00 02 10 00000080 00000000 00000000 00 0000 0000 00 none none\r\n"
          f"wfd_audio_codecs: {want}\r\n"
          f"wfd_presentation_URL: {url} none\r\n"
          f"wfd_client_rtp_ports: RTP/AVP/UDP;unicast {rtp_port} 0 mode=play\r\n")
    first, h, _ = c.expect_reply(c.request("SET_PARAMETER", "rtsp://localhost/wfd1.0", None, m4))
    check("M4 设置格式", "200" in first)
    # M5 → 显示端发 M6 SETUP、M7 PLAY
    first, h, _ = c.expect_reply(c.request("SET_PARAMETER", "rtsp://localhost/wfd1.0", None,
                                           "wfd_trigger_method: SETUP\r\n"))
    check("M5 触发 SETUP", "200" in first)
    end = time.time() + 8
    while time.time() < end and not getattr(c, "sink_play", False):
        c.handle_sink_request(*c.read(max(0.1, end - time.time())))
    check("M6 SETUP", hasattr(c, "sink_setup"), getattr(c, "sink_setup", {}).get("transport", ""))
    check("M7 PLAY", getattr(c, "sink_play", False))
    if not getattr(c, "sink_play", False):
        raise SystemExit
    # 推流
    if args.audio == "aac":
        audio = "audiotestsrc is-live=true wave=sine freq=440 volume=0.15 ! audioconvert ! avenc_aac ! aacparse ! m."
    else:
        audio = ("audiotestsrc is-live=true wave=sine freq=440 volume=0.15 ! audioconvert ! "
                 "audio/x-raw,format=S16BE,rate=48000,channels=2 ! m.")
    pipeline = (f"videotestsrc is-live=true pattern=ball ! video/x-raw,width=1280,height=720,framerate=30/1 ! "
                f"x264enc tune=zerolatency speed-preset=ultrafast key-int-max=30 bitrate=4000 ! "
                f"video/x-h264,profile=constrained-baseline ! h264parse config-interval=-1 ! "
                f"mpegtsmux name=m alignment=7 ! rtpmp2tpay ! udpsink host=127.0.0.1 port={rtp_port} {audio}")
    streamer = subprocess.Popen(["gst-launch-1.0", "-q"] + pipeline.split(),
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    time.sleep(1)
    check("开始推流", streamer.poll() is None,
          "" if streamer.poll() is None else streamer.stderr.read().decode()[-300:])
    # 心跳(真实手机约每 30 秒一次，这里加快)
    t_end = time.time() + args.duration
    beats = 0
    while time.time() < t_end:
        try:
            first, h, _ = c.expect_reply(c.request("GET_PARAMETER", url, {"Session": "12345678"}), timeout=4)
            beats += "200" in first
        except TimeoutError:
            pass
        time.sleep(3)
    check("心跳都有回复", beats >= max(1, int(args.duration // 4)), f"{beats} 次")
    check("显示端请求关键帧(IDR)", getattr(c, "idr_requests", 0) > 0, f"{getattr(c, 'idr_requests', 0)} 次")
    # 结束
    c.request("SET_PARAMETER", url, {"Session": "12345678"}, "wfd_trigger_method: TEARDOWN\r\n")
    end = time.time() + 5
    while time.time() < end and not getattr(c, "sink_teardown", False):
        try:
            first, h, body = c.read(max(0.1, end - time.time()))
        except (ConnectionError, socket.timeout):
            break
        if not first.startswith("RTSP/"):
            c.handle_sink_request(first, h, body)
    check("结束时显示端发 TEARDOWN", getattr(c, "sink_teardown", False))
except (ConnectionError, TimeoutError, socket.timeout) as e:
    check("协商过程", False, str(e))
except SystemExit:
    pass
finally:
    if streamer and streamer.poll() is None:
        streamer.terminate()
    s.close()

print(f"\n{sum(results)}/{len(results)} 项通过", flush=True)
sys.exit(0 if all(results) else 1)
