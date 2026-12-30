import { useState, useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { open, confirm } from "@tauri-apps/plugin-dialog";
import {
  Maximize,
  Play,
  Square,
  ArrowLeft,
  Circle,
  Volume1,
  Volume2,
  RotateCw,
  Star,
  Zap,
  CheckCircle2,
  AlertTriangle,
  Cpu,
  HardDrive,
  Server,
  KeyRound,
  Copy,
  Eye,
  EyeOff,
  FolderInput,
  ArchiveRestore,
  Trash2,
  SlidersHorizontal,
  RefreshCw,
  Download,
  Terminal,
  Package,
  Wrench,
  Power,
  Camera,
  VolumeX,
  Pause,
  Keyboard,
  Link2,
  ZoomIn,
  ZoomOut,
  Send,
  Plug,
  ExternalLink,
} from "lucide-react";
import { notify, gb, task, studio, Preferences, parseNumericIni } from "../workspace";
import { GpuFramePresenter } from "../lib/gpuCanvas";
import { mapClientPointToDevice } from "../lib/touchMap";
import type { Device } from "./DeviceCard";

export type StreamEngine = "gpu" | "h264" | "raw" | "png";
export type StreamTelemetry = {
  engine: StreamEngine | null;
  fps: number | null;
  idle: boolean;
  latencyMs: number | null;
  latencyKind: "input" | "frame" | null;
  inputEngine: string | null;
  dims: { w: number; h: number } | null;
  reconnecting: boolean;
  live: boolean;
};

function usePoll<T>(fn: () => Promise<T>, interval: number, deps: unknown[]) {
  const [value, set] = useState<T>();
  const [error, fail] = useState("");
  useEffect(() => {
    let done = false,
      timer = 0,
      inFlight = false;
    async function tick() {
      if (done || inFlight) return;
      if (interval && document.hidden) {
        timer = window.setTimeout(tick, interval);
        return;
      }
      inFlight = true;
      try {
        const next = await fn();
        if (!done) {
          set(next);
          fail("");
        }
      } catch (e) {
        if (!done) fail(String(e));
      } finally {
        inFlight = false;
      }
      if (!done && interval) timer = window.setTimeout(tick, interval);
    }
    const onVisChange = () => {
      if (!done && interval && !document.hidden) {
        clearTimeout(timer);
        void tick();
      }
    };
    if (interval) document.addEventListener("visibilitychange", onVisChange);
    set(undefined);
    void tick();
    return () => {
      done = true;
      clearTimeout(timer);
      if (interval) document.removeEventListener("visibilitychange", onVisChange);
    };
  }, deps);
  return [value, error] as const;
}

const STREAM_FPS = 60;
const ANDROID_META_CTRL_ON = 4096;

type QueuedInputItem = {
  kind: "input" | "text";
  payload: string;
  reportErr?: boolean;
  measure?: boolean;
};

type PendingScroll = {
  x: number;
  y: number;
  w: number;
  h: number;
  hs: number;
  vs: number;
  fallbackCmd?: string;
};

export function Screen({
  id,
  compact = false,
  detached = false,
  port,
  onTelemetry,
}: {
  id: string;
  compact?: boolean;
  detached?: boolean;
  port?: number;
  onTelemetry?: (t: StreamTelemetry) => void;
}) {
  const rate = STREAM_FPS;
  const [paused, setPaused] = useState(false);
  const [tabHidden, setTabHidden] = useState(() =>
    typeof document !== "undefined" ? document.hidden : false,
  );
  const [zoomFull, setZoomFull] = useState(false);
  const [inputOpen, setInputOpen] = useState(false);
  const [inputMode, setInputMode] = useState<"text" | "url">("text");
  const [inputVal, setInputVal] = useState("");
  const [sending, setSending] = useState(false);
  const [dims, setDims] = useState<{ w: number; h: number } | null>(null);
  const [latencyMs, setLatencyMs] = useState<number | null>(null);
  const [inputLatencyMs, setInputLatencyMs] = useState<number | null>(null);
  const [inputEngine, setInputEngine] = useState<string | null>(null);
  const [liveFps, setLiveFps] = useState<number | null>(null);
  const [streamIdle, setStreamIdle] = useState(false);
  const [engine, setEngine] = useState<StreamEngine | null>(null);
  const [reconnecting, setReconnecting] = useState(false);
  const [streamReady, setStreamReady] = useState(false);
  const [useFallbackPng, setUseFallbackPng] = useState(false);
  const [streamError, setStreamError] = useState("");
  const [ripple, setRipple] = useState<{ x: number; y: number; key: number } | null>(null);

  const stageRef = useRef<HTMLDivElement>(null);
  const chassisRef = useRef<HTMLDivElement>(null);
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const streamEndpointRef = useRef<{ url: string; token: string } | null>(null);
  const inputQueueRef = useRef<QueuedInputItem[]>([]);
  const pendingMoveRef = useRef<string | null>(null);
  const pendingScrollRef = useRef<PendingScroll | null>(null);
  const inputPumpActiveRef = useRef(false);
  const activeDeviceIdRef = useRef(id);
  activeDeviceIdRef.current = id;
  const onTelemetryRef = useRef(onTelemetry);
  onTelemetryRef.current = onTelemetry;
  const angle = useRef(0);
  const start = useRef([0, 0]);
  const lastDragPt = useRef<[number, number, number, number] | null>(null);
  const dragging = useRef(false);
  const lastMoveAt = useRef(0);
  const lastWheelAt = useRef(0);
  const scrollFlushTimerRef = useRef<number | null>(null);
  const lastFrame = useRef<string | undefined>(undefined);
  const dimsRef = useRef<{ w: number; h: number } | null>(null);

  // Automatically suspend streaming when the window/tab is hidden so minimized or occluded
  // windows consume 0% CPU/GPU and 0 MB/s bandwidth, resuming immediately on focus.
  useEffect(() => {
    let hideTimer = 0;
    const onVisChange = () => {
      clearTimeout(hideTimer);
      if (document.hidden) {
        hideTimer = window.setTimeout(() => setTabHidden(true), 120);
      } else {
        setTabHidden(false);
      }
    };
    document.addEventListener("visibilitychange", onVisChange);
    return () => {
      clearTimeout(hideTimer);
      document.removeEventListener("visibilitychange", onVisChange);
    };
  }, []);

  const streamPaused = paused || tabHidden;

  // Primary path: Host GPU gRPC 60 FPS (`SLGR`) -> tuned scrcpy v5.2 H.264 (`SLH2`) ->
  // direct ADB raw (`SLTH`) -> PNG polling fallback, rendered via zero-copy WebGL2 GPU texture.
  useEffect(() => {
    streamEndpointRef.current = null;
    inputQueueRef.current = [];
    pendingMoveRef.current = null;
    pendingScrollRef.current = null;
    if (scrollFlushTimerRef.current !== null) {
      clearTimeout(scrollFlushTimerRef.current);
      scrollFlushTimerRef.current = null;
    }
    dimsRef.current = null;
    setDims(null);
    setUseFallbackPng(false);
    setStreamReady(false);
    setStreamError("");
    setLiveFps(null);
    setLatencyMs(null);
    setInputLatencyMs(null);
    setInputEngine(null);
    setStreamIdle(false);
    setEngine(null);
    setReconnecting(false);
  }, [id]);

  useEffect(() => {
    if (streamPaused || useFallbackPng) return;
    let cancelled = false;
    let activeAbort: AbortController | null = null;
    const decoderBox: { current: VideoDecoder | null } = { current: null };
    let presenter: GpuFramePresenter | null = null;
    let presenterCanvas: HTMLCanvasElement | null = null;

    let pendingVf: VideoFrame | null = null;
    let pendingVfLatency = 0;
    let pendingRgba: {
      natW: number;
      natH: number;
      dispW: number;
      dispH: number;
      arrivedAt: number;
      engine: StreamEngine;
      byteLen: number;
    } | null = null;
    let stagingPixels = new Uint8Array(0);
    let rafId = 0;

    // Rolling 1-second frame arrival timestamps for accurate FPS without idle-gap distortion.
    const frameTimes: number[] = [];
    let lastFrameAt = 0;
    let emaLatency = 0;
    let readyNotified = false;
    let currentEngine: StreamEngine | null = null;
    let lastReportedFps = -1;
    let lastReportedLat = -1;
    let lastReportedIdle: boolean | null = null;

    const getPresenter = (): GpuFramePresenter | null => {
      const canvas = canvasRef.current;
      if (!canvas) return null;
      if (!presenter || presenterCanvas !== canvas) {
        if (presenter) presenter.dispose();
        presenter = new GpuFramePresenter(canvas);
        presenterCanvas = canvas;
      }
      return presenter;
    };

    const clearPending = () => {
      if (rafId) {
        cancelAnimationFrame(rafId);
        rafId = 0;
      }
      if (pendingVf) {
        try {
          pendingVf.close();
        } catch {}
        pendingVf = null;
      }
      pendingRgba = null;
    };

    const closeDecoder = () => {
      clearPending();
      try {
        if (decoderBox.current && decoderBox.current.state !== "closed") {
          decoderBox.current.close();
        }
      } catch {}
      decoderBox.current = null;
    };

    const recordPresentedFrame = (now: number, sampleLatencyMs: number, eng: StreamEngine) => {
      frameTimes.push(now);
      lastFrameAt = now;
      if (sampleLatencyMs > 0) {
        emaLatency =
          emaLatency === 0
            ? sampleLatencyMs
            : emaLatency * 0.72 + sampleLatencyMs * 0.28;
      }
      if (currentEngine !== eng) {
        currentEngine = eng;
        setEngine(eng);
      }
      if (!readyNotified) {
        readyNotified = true;
        setStreamReady(true);
        setStreamError("");
        setReconnecting(false);
        if (emaLatency > 0) {
          const rounded = Math.max(1, Math.round(emaLatency));
          lastReportedLat = rounded;
          setLatencyMs(rounded);
        }
      }
    };

    const paintOnVsync = () => {
      rafId = 0;
      if (cancelled) {
        clearPending();
        return;
      }
      const p = getPresenter();

      if (pendingRgba) {
        const meta = pendingRgba;
        pendingRgba = null;
        if (p) {
          p.presentRgba(
            stagingPixels.subarray(0, meta.byteLen),
            meta.dispW,
            meta.dispH,
          );
        }
        const now = performance.now();
        const lat = Math.max(1, Math.min(250, Math.round(now - meta.arrivedAt)));
        recordPresentedFrame(now, lat, meta.engine);
        if (
          meta.natW > 0 &&
          meta.natH > 0 &&
          (!dimsRef.current ||
            dimsRef.current.w !== meta.natW ||
            dimsRef.current.h !== meta.natH)
        ) {
          dimsRef.current = { w: meta.natW, h: meta.natH };
          setDims({ w: meta.natW, h: meta.natH });
        }
      }

      if (pendingVf) {
        const vf = pendingVf;
        const lat = pendingVfLatency;
        pendingVf = null;
        const dw = vf.displayWidth || vf.codedWidth;
        const dh = vf.displayHeight || vf.codedHeight;
        if (p && dw > 0 && dh > 0) {
          p.presentVideoFrame(vf, dw, dh);
        }
        vf.close();
        const now = performance.now();
        recordPresentedFrame(now, lat, "h264");
        if (
          dw > 0 &&
          dh > 0 &&
          (!dimsRef.current ||
            dimsRef.current.w !== dw ||
            dimsRef.current.h !== dh)
        ) {
          dimsRef.current = { w: dw, h: dh };
          setDims({ w: dw, h: dh });
        }
      }
    };

    const schedulePaint = () => {
      if (!rafId) {
        rafId = requestAnimationFrame(paintOnVsync);
      }
    };

    // Prune 1-second sliding window every 350ms and only commit React state on actual changes.
    const telemetryTimer = window.setInterval(() => {
      if (cancelled || !readyNotified) return;
      const now = performance.now();
      const cutoff = now - 1000;
      let trim = 0;
      while (trim < frameTimes.length && frameTimes[trim] < cutoff) trim++;
      if (trim > 0) frameTimes.splice(0, trim);

      const isIdle = lastFrameAt > 0 && now - lastFrameAt > 750;
      if (isIdle !== lastReportedIdle) {
        lastReportedIdle = isIdle;
        setStreamIdle(isIdle);
      }
      const nextFps = frameTimes.length;
      if (nextFps !== lastReportedFps) {
        lastReportedFps = nextFps;
        setLiveFps(nextFps);
      }
      if (emaLatency > 0) {
        const nextLat = Math.max(1, Math.round(emaLatency));
        if (nextLat !== lastReportedLat) {
          lastReportedLat = nextLat;
          setLatencyMs(nextLat);
        }
      }
    }, 350);

    const extractAvcCodec = (spsPps: Uint8Array): string => {
      for (let i = 0; i + 7 < spsPps.length; i++) {
        let startLen = 0;
        if (
          spsPps[i] === 0 &&
          spsPps[i + 1] === 0 &&
          spsPps[i + 2] === 0 &&
          spsPps[i + 3] === 1
        ) {
          startLen = 4;
        } else if (spsPps[i] === 0 && spsPps[i + 1] === 0 && spsPps[i + 2] === 1) {
          startLen = 3;
        }
        if (startLen > 0) {
          const nalIdx = i + startLen;
          if (nalIdx + 3 < spsPps.length && (spsPps[nalIdx] & 0x1f) === 7) {
            const hex = (n: number) => n.toString(16).padStart(2, "0");
            return `avc1.${hex(spsPps[nalIdx + 1])}${hex(spsPps[nalIdx + 2])}${hex(spsPps[nalIdx + 3])}`;
          }
        }
      }
      return "avc1.42E01E";
    };

    (async () => {
      let info: { url?: string; token?: string } | null = null;
      try {
        info = await studio<{ url?: string; token?: string }>("stream_info", id);
      } catch {
        info = null;
      }
      if (cancelled) return;
      if (!info || !info.url || !info.token) {
        streamEndpointRef.current = null;
        setUseFallbackPng(true);
        return;
      }
      streamEndpointRef.current = { url: info.url, token: info.token };

      const hasWebCodecs =
        typeof VideoDecoder !== "undefined" && typeof EncodedVideoChunk !== "undefined";
      const maxDim = compact ? 640 : zoomFull ? 2400 : 960;
      const codec = hasWebCodecs ? "auto" : "raw";
      const streamUrl = `${info.url}/stream/${encodeURIComponent(id)}?codec=${codec}&max=${maxDim}&token=${encodeURIComponent(info.token)}`;

      let consecutiveFailures = 0;

      while (!cancelled) {
        const abort = new AbortController();
        activeAbort = abort;
        let receivedAnyPacket = false;

        try {
          const res = await fetch(streamUrl, { signal: abort.signal });
          if (!res.ok || !res.body) {
            throw new Error(`Stream HTTP ${res.status}`);
          }
          const reader = res.body.getReader();
          // 3 MiB ring buffer + cached DataView fits 432x960 SLGR frames (~1.66 MiB) with minimal RAM.
          let buf = new Uint8Array(3 * 1024 * 1024);
          let bufView = new DataView(buf.buffer);
          let bufHead = 0;
          let bufTail = 0;

          let spsPps: Uint8Array | null = null;
          let decoderConfigured = false;
          let needKeyFrame = true;
          let chunkSeq = 1;
          const decodeStartMap = new Map<number, number>();
          let sliceStart = performance.now();

          const appendChunk = (chunk: Uint8Array) => {
            const avail = bufTail - bufHead;
            if (avail === 0) {
              bufHead = 0;
              bufTail = 0;
            }
            if (bufTail + chunk.length > buf.length) {
              if (avail + chunk.length <= buf.length) {
                buf.copyWithin(0, bufHead, bufTail);
                bufHead = 0;
                bufTail = avail;
              } else {
                const next = new Uint8Array(
                  Math.max(avail + chunk.length, buf.length * 2),
                );
                if (avail > 0) next.set(buf.subarray(bufHead, bufTail), 0);
                buf = next;
                bufView = new DataView(buf.buffer);
                bufHead = 0;
                bufTail = avail;
              }
            }
            buf.set(chunk, bufTail);
            bufTail += chunk.length;
          };

          const isPacketMagic = (o: number) =>
            buf[o] === 0x53 &&
            buf[o + 1] === 0x4c &&
            ((buf[o + 2] === 0x47 && buf[o + 3] === 0x52) || // "SLGR" (Host GPU gRPC)
              (buf[o + 2] === 0x48 && buf[o + 3] === 0x32) || // "SLH2" (H.264 scrcpy)
              (buf[o + 2] === 0x54 && buf[o + 3] === 0x48)); // "SLTH" (Raw fallback)

          const ensureH264Decoder = (codecStr: string, w: number, h: number) => {
            closeDecoder();
            const dec = new VideoDecoder({
              output: (vf) => {
                if (cancelled) {
                  vf.close();
                  return;
                }
                const sentAt = decodeStartMap.get(vf.timestamp);
                decodeStartMap.delete(vf.timestamp);
                const lat =
                  sentAt !== undefined
                    ? Math.max(1, Math.min(250, Math.round(performance.now() - sentAt)))
                    : 1;
                if (pendingVf) {
                  try {
                    pendingVf.close();
                  } catch {}
                }
                pendingVf = vf;
                pendingVfLatency = lat;
                schedulePaint();
              },
              error: () => {
                decoderConfigured = false;
                needKeyFrame = true;
              },
            });
            const baseCfg: VideoDecoderConfig = {
              codec: codecStr,
              codedWidth: w,
              codedHeight: h,
              optimizeForLatency: true,
              hardwareAcceleration: "prefer-hardware",
            };
            try {
              dec.configure(baseCfg);
            } catch {
              dec.configure({
                ...baseCfg,
                hardwareAcceleration: "no-preference",
              });
            }
            decoderBox.current = dec;
            decoderConfigured = true;
            needKeyFrame = true;
          };

          while (!cancelled) {
            const { value, done } = await reader.read();
            if (done || !value) break;
            const chunkArrivedAt = performance.now();
            appendChunk(value);

            let latestRgbaOffset = -1;
            let latestRgbaMeta: {
              natW: number;
              natH: number;
              dispW: number;
              dispH: number;
              payloadLen: number;
              engine: StreamEngine;
            } | null = null;

            while (bufTail - bufHead >= 24) {
              if (!isPacketMagic(bufHead)) {
                let found = -1;
                for (let i = bufHead + 1; i <= bufTail - 4; i++) {
                  if (isPacketMagic(i)) {
                    found = i;
                    break;
                  }
                }
                if (found >= 0) {
                  bufHead = found;
                } else {
                  bufHead = Math.max(bufHead, bufTail - 3);
                  break;
                }
                if (bufTail - bufHead < 24) break;
              }

              const b2 = buf[bufHead + 2];
              const b3 = buf[bufHead + 3];
              const isH264 = b2 === 0x48 && b3 === 0x32;
              const isGrpc = b2 === 0x47 && b3 === 0x52;

              const hdrOff = buf.byteOffset + bufHead;
              const f1 = bufView.getUint32(hdrOff + 4, true);
              const f2 = bufView.getUint32(hdrOff + 8, true);
              const f3 = bufView.getUint32(hdrOff + 12, true);
              const f4 = bufView.getUint32(hdrOff + 16, true);
              const payloadLen = bufView.getUint32(hdrOff + 20, true);
              const totalLen = 24 + payloadLen;
              if (bufTail - bufHead < totalLen) break;

              receivedAnyPacket = true;
              consecutiveFailures = 0;

              if (isH264 && hasWebCodecs) {
                const videoW = f1;
                const videoH = f2;
                const flags = f3;
                const isConfig = (flags & 1) !== 0;
                const isKey = (flags & 2) !== 0;
                const payload = buf.subarray(bufHead + 24, bufHead + totalLen);

                if (isConfig) {
                  spsPps = new Uint8Array(payload);
                  const codecStr = extractAvcCodec(spsPps);
                  try {
                    ensureH264Decoder(codecStr, videoW, videoH);
                  } catch {
                    decoderConfigured = false;
                  }
                } else if (
                  decoderConfigured &&
                  decoderBox.current &&
                  decoderBox.current.state === "configured"
                ) {
                  // Backlog guard: drop queued delta frames if decoder falls >2 frames behind
                  // so latency stays low instead of accumulating 267ms+ stalls.
                  if (decoderBox.current.decodeQueueSize > 2 && !isKey) {
                    needKeyFrame = true;
                  }
                  if (!needKeyFrame || isKey) {
                    let chunkData: Uint8Array;
                    if (isKey && spsPps) {
                      chunkData = new Uint8Array(spsPps.length + payload.length);
                      chunkData.set(spsPps, 0);
                      chunkData.set(payload, spsPps.length);
                    } else {
                      chunkData = new Uint8Array(payload);
                    }
                    const ts = chunkSeq++ * 16666;
                    if (decodeStartMap.size > 64) decodeStartMap.clear();
                    decodeStartMap.set(ts, chunkArrivedAt);
                    try {
                      decoderBox.current.decode(
                        new EncodedVideoChunk({
                          type: isKey ? "key" : "delta",
                          timestamp: ts,
                          data: chunkData,
                        }),
                      );
                      if (isKey) needKeyFrame = false;
                    } catch {
                      needKeyFrame = true;
                    }
                  }
                }
              } else {
                // Uncompressed RGBA frame ("SLGR" Host GPU gRPC or "SLTH" raw fallback).
                // Keep only the latest complete frame in this TCP burst for 1-frame max latency.
                const expectedBytes = f3 * f4 * 4;
                if (f3 > 0 && f4 > 0 && payloadLen === expectedBytes) {
                  latestRgbaOffset = bufHead + 24;
                  latestRgbaMeta = {
                    natW: f1,
                    natH: f2,
                    dispW: f3,
                    dispH: f4,
                    payloadLen,
                    engine: isGrpc ? "gpu" : "raw",
                  };
                }
              }

              bufHead += totalLen;
            }

            if (latestRgbaMeta && latestRgbaOffset >= 0) {
              if (stagingPixels.length < latestRgbaMeta.payloadLen) {
                stagingPixels = new Uint8Array(latestRgbaMeta.payloadLen);
              }
              stagingPixels.set(
                buf.subarray(
                  latestRgbaOffset,
                  latestRgbaOffset + latestRgbaMeta.payloadLen,
                ),
                0,
              );
              pendingRgba = {
                natW: latestRgbaMeta.natW,
                natH: latestRgbaMeta.natH,
                dispW: latestRgbaMeta.dispW,
                dispH: latestRgbaMeta.dispH,
                arrivedAt: chunkArrivedAt,
                engine: latestRgbaMeta.engine,
                byteLen: latestRgbaMeta.payloadLen,
              };
              schedulePaint();
            }

            if (bufHead === bufTail) {
              bufHead = 0;
              bufTail = 0;
            }

            // Cooperative macrotask yield so buffered TCP microtask storms never starve UI
            // pointer/keyboard events or trigger WebView "Page Unresponsive" warnings.
            if (performance.now() - sliceStart >= 6) {
              await new Promise((r) => window.setTimeout(r, 0));
              sliceStart = performance.now();
            }
          }
        } catch (e) {
          if (cancelled || abort.signal.aborted) break;
          if (!readyNotified) setStreamError(String(e));
        } finally {
          closeDecoder();
        }

        if (cancelled) break;
        consecutiveFailures = receivedAnyPacket ? 1 : consecutiveFailures + 1;
        if (!readyNotified && consecutiveFailures >= 4) {
          setUseFallbackPng(true);
          break;
        }
        setReconnecting(true);
        const backoff = Math.min(2000, 250 * Math.pow(2, Math.min(consecutiveFailures - 1, 3)));
        await new Promise((r) => window.setTimeout(r, backoff));
      }
    })();

    return () => {
      cancelled = true;
      window.clearInterval(telemetryTimer);
      if (activeAbort) activeAbort.abort();
      closeDecoder();
      if (presenter) {
        presenter.dispose();
        presenter = null;
        presenterCanvas = null;
      }
    };
  }, [id, rate, streamPaused, compact, zoomFull, useFallbackPng]);

  // Fallback path: PNG polling (used in Playwright mock tests or if stream unavailable).
  const [polledFrame, pngError] = usePoll(
    async () => {
      if (!useFallbackPng) return undefined as unknown as string;
      const t0 = performance.now();
      const f = await studio<string>("frame", id);
      setLatencyMs(Math.max(1, Math.round(performance.now() - t0)));
      return f;
    },
    streamPaused || !useFallbackPng ? 0 : Math.max(16, Math.round(1000 / rate)),
    [id, rate, streamPaused, useFallbackPng],
  );

  if (polledFrame) lastFrame.current = polledFrame;
  const frame = useFallbackPng
    ? polledFrame || (paused ? lastFrame.current : undefined)
    : undefined;
  const isLive = useFallbackPng ? !!frame : streamReady;
  const error = useFallbackPng ? pngError : streamError;

  const shownLatencyMs = inputLatencyMs ?? latencyMs;
  const shownLatencyKind: "input" | "frame" | null =
    inputLatencyMs !== null ? "input" : latencyMs !== null ? "frame" : null;

  useEffect(() => {
    onTelemetryRef.current?.({
      engine: useFallbackPng ? "png" : engine,
      fps: liveFps,
      idle: streamIdle,
      latencyMs: shownLatencyMs,
      latencyKind: shownLatencyKind,
      inputEngine,
      dims,
      reconnecting,
      live: isLive && !paused,
    });
  }, [
    engine,
    useFallbackPng,
    liveFps,
    streamIdle,
    shownLatencyMs,
    shownLatencyKind,
    inputEngine,
    dims,
    reconnecting,
    isLive,
    paused,
  ]);

  const dispatchInputNow = async (
    targetId: string,
    cmd: string,
  ): Promise<string | null> => {
    const ep = streamEndpointRef.current;
    if (ep) {
      try {
        const res = await fetch(
          `${ep.url}/input/${encodeURIComponent(targetId)}?token=${encodeURIComponent(ep.token)}`,
          {
            method: "POST",
            body: cmd,
          },
        );
        if (res.ok) {
          return res.headers.get("X-Input-Engine") || "direct";
        }
        if (res.status === 400) {
          throw new Error((await res.text()) || "Invalid input");
        }
      } catch (err) {
        if (err instanceof Error && err.message === "Invalid input") {
          throw err;
        }
        // Fall through to Tauri IPC if loopback HTTP server restarted or is unavailable.
      }
    }
    await studio("input", targetId, cmd);
    return "ipc";
  };

  const dispatchTextNow = async (
    targetId: string,
    raw: string,
  ): Promise<string | null> => {
    const ep = streamEndpointRef.current;
    if (ep) {
      try {
        const res = await fetch(
          `${ep.url}/text/${encodeURIComponent(targetId)}?token=${encodeURIComponent(ep.token)}`,
          {
            method: "POST",
            body: raw,
          },
        );
        if (res.ok) {
          return res.headers.get("X-Input-Engine") || "direct";
        }
        if (res.status === 400) {
          throw new Error((await res.text()) || "Invalid text");
        }
      } catch (err) {
        if (err instanceof Error && err.message === "Invalid text") {
          throw err;
        }
        // Fall through to Tauri IPC.
      }
    }
    await studio("input_text", targetId, raw);
    return "ipc";
  };

  const pumpInputQueue = async () => {
    if (inputPumpActiveRef.current) return;
    inputPumpActiveRef.current = true;
    try {
      while (true) {
        let item = inputQueueRef.current.shift();
        if (!item && pendingMoveRef.current !== null) {
          item = { kind: "input", payload: pendingMoveRef.current, measure: false };
          pendingMoveRef.current = null;
        }
        if (!item && pendingScrollRef.current !== null) {
          const sc = pendingScrollRef.current;
          pendingScrollRef.current = null;
          const cmd =
            sc.fallbackCmd ??
            `scroll ${sc.x} ${sc.y} ${sc.w} ${sc.h} ${sc.hs.toFixed(3)} ${sc.vs.toFixed(3)}`;
          item = { kind: "input", payload: cmd, measure: false };
        }
        if (!item) break;
        const targetId = activeDeviceIdRef.current;
        const t0 = performance.now();
        try {
          const eng =
            item.kind === "text"
              ? await dispatchTextNow(targetId, item.payload)
              : await dispatchInputNow(targetId, item.payload);
          if (item.measure && activeDeviceIdRef.current === targetId) {
            const rtt = Math.max(1, Math.round(performance.now() - t0));
            setInputLatencyMs(rtt);
            if (eng) setInputEngine(eng);
          }
        } catch (e) {
          if (item.reportErr) notify(e, "error");
        }
      }
    } finally {
      inputPumpActiveRef.current = false;
      if (
        inputQueueRef.current.length > 0 ||
        pendingMoveRef.current !== null ||
        pendingScrollRef.current !== null
      ) {
        void pumpInputQueue();
      }
    }
  };

  const enqueueInput = (
    kind: "down" | "move" | "up" | "scroll" | "key" | "tap",
    cmd: string,
    reportErr = false,
  ) => {
    if (kind === "move") {
      // Latest-move coalescing: never build backlog during fast drags.
      pendingMoveRef.current = cmd;
      void pumpInputQueue();
      return;
    }
    if (kind === "down" || kind === "tap") {
      // Drop stale move/scroll backlogs immediately so taps & clicks execute right away.
      pendingMoveRef.current = null;
      pendingScrollRef.current = null;
      if (scrollFlushTimerRef.current !== null) {
        clearTimeout(scrollFlushTimerRef.current);
        scrollFlushTimerRef.current = null;
      }
      inputQueueRef.current.push({ kind: "input", payload: cmd, reportErr, measure: true });
    } else if (kind === "up") {
      // Flush final drag position strictly BEFORE finger-up so drags never lose their endpoint.
      if (pendingMoveRef.current !== null) {
        inputQueueRef.current.push({
          kind: "input",
          payload: pendingMoveRef.current,
          reportErr: false,
          measure: false,
        });
        pendingMoveRef.current = null;
      }
      inputQueueRef.current.push({ kind: "input", payload: cmd, reportErr, measure: true });
    } else {
      inputQueueRef.current.push({
        kind: "input",
        payload: cmd,
        reportErr,
        measure: kind !== "scroll",
      });
    }
    void pumpInputQueue();
  };

  // Enqueue text strictly in FIFO order alongside keys & touch events, coalescing consecutive
  // printable characters into one batched request while another input is in flight.
  const enqueueText = (raw: string, reportErr = true) => {
    if (!raw) return;
    const q = inputQueueRef.current;
    const tail = q[q.length - 1];
    if (
      tail &&
      tail.kind === "text" &&
      tail.payload.length + raw.length <= 280
    ) {
      tail.payload += raw;
    } else {
      q.push({ kind: "text", payload: raw, reportErr, measure: true });
    }
    void pumpInputQueue();
  };

  const sendInput = (cmd: string) => enqueueInput("key", cmd, true);

  const sendTextFast = async (raw: string) => {
    const targetId = activeDeviceIdRef.current;
    const t0 = performance.now();
    const eng = await dispatchTextNow(targetId, raw);
    if (activeDeviceIdRef.current === targetId) {
      setInputLatencyMs(Math.max(1, Math.round(performance.now() - t0)));
      if (eng) setInputEngine(eng);
    }
  };

  const takeShot = async () => {
    try {
      const saved = await invoke<string>("take_screenshot", { id });
      notify(saved ? `Saved screenshot: ${saved}` : "Screenshot saved", "success");
    } catch (e) {
      notify(e, "error");
    }
  };

  const rotateScreen = () => {
    // Keep rotation state synced with observed landscape/portrait orientation.
    if (dimsRef.current) {
      const isLandscape = dimsRef.current.w > dimsRef.current.h;
      const curLandscape = angle.current % 2 === 1;
      if (isLandscape !== curLandscape) {
        angle.current = isLandscape ? 1 : 0;
      }
    }
    invoke("adb_shell", {
      id,
      cmd: "wm user-rotation lock " + (angle.current = (angle.current + 1) % 4),
    })
      .then(() => notify("Rotated display 90°", "info"))
      .catch((e) => notify(e, "error"));
  };

  const submitQuickInput = async () => {
    const val = inputVal.trim();
    if (!val || sending) return;
    setSending(true);
    try {
      if (inputMode === "text") {
        await sendTextFast(val);
        notify("Sent text to device", "success");
      } else {
        await studio("open_url", id, val);
        notify("Opened URL on device", "success");
      }
      setInputVal("");
    } catch (e) {
      notify(e, "error");
    } finally {
      setSending(false);
    }
  };

  const mapPointer = (e: React.PointerEvent<HTMLElement> | React.WheelEvent<HTMLElement>) => {
    const el = e.currentTarget;
    const rect = el.getBoundingClientRect();
    const mediaW =
      el instanceof HTMLCanvasElement
        ? el.width
        : el instanceof HTMLImageElement
          ? el.naturalWidth
          : 0;
    const mediaH =
      el instanceof HTMLCanvasElement
        ? el.height
        : el instanceof HTMLImageElement
          ? el.naturalHeight
          : 0;
    const targetW = dimsRef.current?.w || mediaW || Math.round(rect.width) || 1;
    const targetH = dimsRef.current?.h || mediaH || Math.round(rect.height) || 1;
    return mapClientPointToDevice(
      e.clientX,
      e.clientY,
      rect,
      mediaW || targetW,
      mediaH || targetH,
      targetW,
      targetH,
    );
  };

  const placeRipple = (clientX: number, clientY: number, fallbackRect: DOMRect) => {
    const hostRect = chassisRef.current?.getBoundingClientRect() ?? fallbackRect;
    setRipple({
      x: clientX - hostRect.left,
      y: clientY - hostRect.top,
      key: Date.now(),
    });
  };

  const handleCanvasPointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (e.button !== 0) return;
    stageRef.current?.focus({ preventScroll: true });
    const pt = mapPointer(e);
    if (!pt.inside) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    start.current = [pt.x, pt.y];
    lastDragPt.current = [pt.x, pt.y, pt.w, pt.h];
    dragging.current = true;
    lastMoveAt.current = performance.now();
    placeRipple(e.clientX, e.clientY, e.currentTarget.getBoundingClientRect());
    enqueueInput("down", `down ${pt.x} ${pt.y} ${pt.w} ${pt.h}`);
  };

  const handleCanvasPointerMove = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (!dragging.current) return;
    const now = performance.now();
    if (now - lastMoveAt.current < 8) return;
    lastMoveAt.current = now;
    const pt = mapPointer(e);
    lastDragPt.current = [pt.x, pt.y, pt.w, pt.h];
    enqueueInput("move", `move ${pt.x} ${pt.y} ${pt.w} ${pt.h}`);
  };

  const handleCanvasPointerUp = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (!dragging.current) return;
    dragging.current = false;
    try {
      e.currentTarget.releasePointerCapture(e.pointerId);
    } catch {}
    const pt = mapPointer(e);
    lastDragPt.current = null;
    const [ax, ay] = start.current;
    enqueueInput("up", `up ${pt.x} ${pt.y} ${pt.w} ${pt.h} ${ax} ${ay}`);
  };

  // Release stuck touch contact if the window loses focus mid-drag (e.g. Alt-Tab).
  useEffect(() => {
    const onBlur = () => {
      if (!dragging.current) return;
      dragging.current = false;
      const last = lastDragPt.current;
      lastDragPt.current = null;
      if (last) {
        const [x, y, w, h] = last;
        const [ax, ay] = start.current;
        enqueueInput("up", `up ${x} ${y} ${w} ${h} ${ax} ${ay}`);
      }
    };
    window.addEventListener("blur", onBlur);
    return () => {
      window.removeEventListener("blur", onBlur);
      if (scrollFlushTimerRef.current !== null) {
        clearTimeout(scrollFlushTimerRef.current);
        scrollFlushTimerRef.current = null;
      }
    };
  }, []);

  const handleWheel = (e: React.WheelEvent<HTMLElement>) => {
    if (!isLive) return;
    const pt = mapPointer(e);
    if (!pt.inside) return;
    if (!useFallbackPng) {
      const normDelta = (d: number) => {
        if (d === 0) return 0;
        const mag = Math.max(0.2, Math.min(1.0, Math.abs(d) / 240));
        return d > 0 ? -mag : mag;
      };
      const hs = normDelta(e.deltaX);
      const vs = normDelta(e.deltaY);
      if (hs === 0 && vs === 0) return;
      const prev = pendingScrollRef.current;
      if (prev && !prev.fallbackCmd) {
        prev.x = pt.x;
        prev.y = pt.y;
        prev.w = pt.w;
        prev.h = pt.h;
        prev.hs = Math.max(-1, Math.min(1, prev.hs + hs));
        prev.vs = Math.max(-1, Math.min(1, prev.vs + vs));
      } else {
        pendingScrollRef.current = { x: pt.x, y: pt.y, w: pt.w, h: pt.h, hs, vs };
      }
      if (!inputPumpActiveRef.current && scrollFlushTimerRef.current === null) {
        scrollFlushTimerRef.current = window.setTimeout(() => {
          scrollFlushTimerRef.current = null;
          void pumpInputQueue();
        }, 22);
      }
      return;
    }
    const now = performance.now();
    if (now - lastWheelAt.current < 90) return;
    lastWheelAt.current = now;
    const delta = Math.round(Math.min(pt.h * 0.25, Math.max(120, Math.abs(e.deltaY) * 2.4)));
    const y2 =
      e.deltaY > 0
        ? Math.max(20, pt.y - delta)
        : Math.min(pt.h - 20, pt.y + delta);
    pendingScrollRef.current = {
      x: pt.x,
      y: pt.y,
      w: pt.w,
      h: pt.h,
      hs: 0,
      vs: 0,
      fallbackCmd: `swipe ${pt.x} ${pt.y} ${pt.x} ${y2} 110`,
    };
    void pumpInputQueue();
  };

  const dispatchKey = (e: KeyboardEvent | React.KeyboardEvent) => {
    if (
      e.target instanceof HTMLInputElement ||
      e.target instanceof HTMLTextAreaElement ||
      (e.target instanceof HTMLElement && e.target.isContentEditable)
    ) {
      return;
    }
    if ("isComposing" in e && e.isComposing) return;

    // Ctrl/Cmd clipboard & edit shortcuts forwarded directly to the active Android field
    if ((e.ctrlKey || e.metaKey) && !e.altKey) {
      const lower = e.key.toLowerCase();
      if (lower === "v") {
        e.preventDefault();
        navigator.clipboard
          ?.readText()
          .then((txt) => {
            const clean = txt.replace(/[\r\n]+/g, " ");
            if (clean) enqueueText(clean, true);
          })
          .catch(() => {});
        return;
      }
      if (lower === "a") {
        e.preventDefault();
        sendInput(`keycombo KEYCODE_A ${ANDROID_META_CTRL_ON}`);
        return;
      }
      if (lower === "c") {
        e.preventDefault();
        sendInput(`keycombo KEYCODE_C ${ANDROID_META_CTRL_ON}`);
        window.setTimeout(() => {
          invoke<string>("clipboard_sync", {
            id: activeDeviceIdRef.current,
            direction: "get",
            text: null,
          })
            .then((txt) => {
              if (txt) navigator.clipboard?.writeText(txt).catch(() => {});
            })
            .catch(() => {});
        }, 120);
        return;
      }
      if (lower === "x") {
        e.preventDefault();
        sendInput(`keycombo KEYCODE_X ${ANDROID_META_CTRL_ON}`);
        return;
      }
      if (lower === "z") {
        e.preventDefault();
        sendInput(`keycombo KEYCODE_Z ${ANDROID_META_CTRL_ON}`);
        return;
      }
    }

    const code: Record<string, string> = {
      Enter: "ENTER",
      Backspace: "DEL",
      Delete: "FORWARD_DEL",
      Tab: "TAB",
      " ": "SPACE",
      Escape: "BACK",
      ArrowLeft: "DPAD_LEFT",
      ArrowRight: "DPAD_RIGHT",
      ArrowUp: "DPAD_UP",
      ArrowDown: "DPAD_DOWN",
      Home: "MOVE_HOME",
      End: "MOVE_END",
      PageUp: "PAGE_UP",
      PageDown: "PAGE_DOWN",
    };
    const mapped = code[e.key];
    if (mapped && !e.metaKey && !e.ctrlKey && !e.altKey) {
      e.preventDefault();
      sendInput("keyevent KEYCODE_" + mapped);
      return;
    }

    // All printable characters (uppercase A-Z, lowercase a-z, 0-9, @, symbols, and Unicode via Shift/AltGr/IME)
    // queued in strict FIFO order alongside navigation keys & touch events.
    if (!e.metaKey && (!e.ctrlKey || e.altKey)) {
      const chars = Array.from(e.key);
      if (chars.length === 1) {
        const cp = chars[0].codePointAt(0) ?? 0;
        if (cp >= 0x21 && cp !== 0x7f) {
          e.preventDefault();
          enqueueText(chars[0], true);
        }
      }
    }
  };

  const dispatchKeyRef = useRef(dispatchKey);
  dispatchKeyRef.current = dispatchKey;

  useEffect(() => {
    if (!detached || !isLive) return;
    const onWinKey = (e: KeyboardEvent) => dispatchKeyRef.current(e);
    window.addEventListener("keydown", onWinKey);
    return () => window.removeEventListener("keydown", onWinKey);
  }, [detached, isLive]);

  const orientation = dims
    ? dims.w > dims.h
      ? "Landscape"
      : "Portrait"
    : null;
  const iconOnlyRail = compact || detached;
  const mediaAspectStyle = dims
    ? { aspectRatio: `${dims.w} / ${dims.h}` }
    : undefined;
  const latencyTooltip =
    shownLatencyKind === "input"
      ? `Measured input round-trip: ${shownLatencyMs} ms${inputEngine ? ` (${inputEngine})` : ""}`
      : `Frame paint latency: ${shownLatencyMs} ms (click screen to measure real input RTT)`;

  return (
    <div
      ref={stageRef}
      className={`disp-shell ${compact ? "compact" : ""} ${detached ? "detached" : ""}`}
      tabIndex={0}
      onKeyDown={detached ? undefined : dispatchKey}
    >
      {/* ── Top Telemetry & Stream Strip (in-app Display tab only) ── */}
      {!compact && !detached && (
        <div className="disp-bar">
          <div className="disp-bar-left">
            <span
              className={`disp-live-pill ${paused ? "paused" : reconnecting ? "paused" : isLive ? "live" : ""}`}
            >
              <span className="disp-live-dot" />
              {paused
                ? "PAUSED"
                : reconnecting
                  ? "RECONNECTING"
                  : isLive
                    ? "LIVE"
                    : "CONNECTING"}
            </span>
            {engine && !paused && isLive && (
              <span
                className={`disp-meta-chip disp-engine-chip ${engine === "gpu" ? "gpu" : ""}`}
                title={
                  engine === "gpu"
                    ? "Host GPU direct gRPC stream (zero guest encoding)"
                    : engine === "h264"
                      ? "scrcpy v5.2 H.264 stream"
                      : "Raw framebuffer fallback"
                }
              >
                {engine === "gpu" ? "GPU" : engine === "h264" ? "H264" : "RAW"}
              </span>
            )}
            {dims && (
              <span className="disp-meta-chip">
                {dims.w} × {dims.h} · {orientation}
              </span>
            )}
            {liveFps !== null && !paused && isLive && (
              <span className="disp-meta-chip">
                {streamIdle ? "Idle" : `${liveFps} FPS`}
              </span>
            )}
            {shownLatencyMs !== null && !paused && isLive && (
              <span
                className="disp-meta-chip"
                data-latency-kind={shownLatencyKind || undefined}
                title={latencyTooltip}
              >
                {shownLatencyKind === "input"
                  ? `Touch ${shownLatencyMs} ms`
                  : `${shownLatencyMs} ms`}
              </span>
            )}
            {port ? (
              <span className="disp-meta-chip">emulator-{port}</span>
            ) : null}
          </div>

          <div className="disp-bar-right">
            <button
              type="button"
              className="btn-secondary btn-sm"
              title={paused ? "Resume stream" : "Pause stream"}
              onClick={() => setPaused((p) => !p)}
            >
              {paused ? <Play size={13} /> : <Pause size={13} />}
              {paused ? "Resume" : "Pause"}
            </button>

            <button
              type="button"
              className="btn-secondary btn-sm"
              title={zoomFull ? "Fit to stage" : "Actual size"}
              onClick={() => setZoomFull((z) => !z)}
            >
              {zoomFull ? <ZoomOut size={13} /> : <ZoomIn size={13} />}
              {zoomFull ? "Fit" : "1:1"}
            </button>

            <button
              type="button"
              className="btn-secondary btn-sm"
              title="Open detached Android display window"
              onClick={() =>
                invoke("open_display_window", { id }).catch((e) =>
                  notify(e, "error"),
                )
              }
            >
              <ExternalLink size={13} />
              Pop out
            </button>

            <button
              type="button"
              className="btn-secondary btn-sm"
              title="Fullscreen"
              onClick={() =>
                document.fullscreenElement
                  ? document.exitFullscreen()
                  : stageRef.current?.requestFullscreen()
              }
            >
              <Maximize size={13} />
            </button>
          </div>
        </div>
      )}

      {/* ── Main Matte Viewport + Vertical Hardware Side Rail ── */}
      <div className="disp-stage">
        <div className={`disp-viewport ${zoomFull ? "zoom-full" : ""}`}>
          {error && !isLive ? (
            <div className="disp-status-msg error">{error}</div>
          ) : useFallbackPng ? (
            !frame ? (
              <div className="disp-status-msg">
                <span className="spinner" />
                <span>Connecting to Android display…</span>
              </div>
            ) : (
              <div ref={chassisRef} className="disp-chassis">
                <img
                  draggable={false}
                  alt={id}
                  src={"data:image/png;base64," + frame}
                  style={mediaAspectStyle}
                  onLoad={(e) => {
                    const el = e.currentTarget;
                    if (
                      el.naturalWidth &&
                      el.naturalHeight &&
                      (!dims ||
                        dims.w !== el.naturalWidth ||
                        dims.h !== el.naturalHeight)
                    ) {
                      dimsRef.current = { w: el.naturalWidth, h: el.naturalHeight };
                      setDims({ w: el.naturalWidth, h: el.naturalHeight });
                    }
                  }}
                  onPointerDown={(e) => {
                    if (e.button !== 0) return;
                    stageRef.current?.focus({ preventScroll: true });
                    const pt = mapPointer(e);
                    if (!pt.inside) return;
                    start.current = [pt.x, pt.y];
                    dragging.current = true;
                    placeRipple(
                      e.clientX,
                      e.clientY,
                      e.currentTarget.getBoundingClientRect(),
                    );
                  }}
                  onPointerUp={(e) => {
                    if (!dragging.current) return;
                    dragging.current = false;
                    const pt = mapPointer(e);
                    const [a, b] = start.current;
                    enqueueInput(
                      "tap",
                      Math.hypot(pt.x - a, pt.y - b) < 15
                        ? `tap ${pt.x} ${pt.y} ${pt.w} ${pt.h}`
                        : `swipe ${a} ${b} ${pt.x} ${pt.y} 240`,
                      true,
                    );
                  }}
                  onWheel={handleWheel}
                />
                {ripple && (
                  <span
                    key={ripple.key}
                    className="disp-ripple"
                    style={{ left: ripple.x, top: ripple.y }}
                    onAnimationEnd={() => setRipple(null)}
                  />
                )}
              </div>
            )
          ) : (
            <>
              {!streamReady && (
                <div className="disp-status-msg">
                  <span className="spinner" />
                  <span>Connecting to Android display…</span>
                </div>
              )}
              <div
                ref={chassisRef}
                className="disp-chassis"
                style={streamReady ? undefined : { display: "none" }}
              >
                <canvas
                  ref={canvasRef}
                  aria-label={id}
                  style={mediaAspectStyle}
                  onPointerDown={handleCanvasPointerDown}
                  onPointerMove={handleCanvasPointerMove}
                  onPointerUp={handleCanvasPointerUp}
                  onPointerCancel={handleCanvasPointerUp}
                  onLostPointerCapture={handleCanvasPointerUp}
                  onWheel={handleWheel}
                />
                {ripple && (
                  <span
                    key={ripple.key}
                    className="disp-ripple"
                    style={{ left: ripple.x, top: ripple.y }}
                    onAnimationEnd={() => setRipple(null)}
                  />
                )}
              </div>
            </>
          )}
        </div>

        {/* Vertical Tactile Hardware Control Rail */}
        <aside className="disp-rail" aria-label="Hardware controls">
          <div className="disp-rail-group">
            {!iconOnlyRail && <span className="disp-rail-label">SYS</span>}
            <button
              type="button"
              className="disp-rail-btn"
              title="Power / Wake"
              onClick={() => sendInput("keyevent KEYCODE_POWER")}
            >
              <Power size={15} />
              {!iconOnlyRail && <span>Power</span>}
            </button>
            <button
              type="button"
              className="disp-rail-btn"
              title="Capture screenshot"
              onClick={takeShot}
            >
              <Camera size={15} />
              {!iconOnlyRail && <span>Shot</span>}
            </button>
            <button
              type="button"
              className="disp-rail-btn"
              title="Rotate 90°"
              onClick={rotateScreen}
            >
              <RotateCw size={15} />
              {!iconOnlyRail && <span>Rotate</span>}
            </button>
          </div>

          {!compact && (
            <div className="disp-rail-group">
              {!iconOnlyRail && <span className="disp-rail-label">VOL</span>}
              <button
                type="button"
                className="disp-rail-btn"
                title="Volume up"
                onClick={() => sendInput("keyevent 24")}
              >
                <Volume2 size={15} />
                {!iconOnlyRail && <span>Vol +</span>}
              </button>
              <button
                type="button"
                className="disp-rail-btn"
                title="Volume down"
                onClick={() => sendInput("keyevent 25")}
              >
                <Volume1 size={15} />
                {!iconOnlyRail && <span>Vol −</span>}
              </button>
              {!detached && (
                <button
                  type="button"
                  className="disp-rail-btn"
                  title="Mute audio"
                  onClick={() => sendInput("keyevent 164")}
                >
                  <VolumeX size={15} />
                  <span>Mute</span>
                </button>
              )}
            </div>
          )}

          <div className="disp-rail-group">
            {!iconOnlyRail && <span className="disp-rail-label">NAV</span>}
            <button
              type="button"
              className="disp-rail-btn"
              title="Back"
              onClick={() => sendInput("keyevent 4")}
            >
              <ArrowLeft size={15} />
              {!iconOnlyRail && <span>Back</span>}
            </button>
            <button
              type="button"
              className="disp-rail-btn"
              title="Home"
              onClick={() => sendInput("keyevent 3")}
            >
              <Circle size={13.5} />
              {!iconOnlyRail && <span>Home</span>}
            </button>
            <button
              type="button"
              className="disp-rail-btn"
              title="Overview"
              onClick={() => sendInput("keyevent 187")}
            >
              <Square size={13.5} />
              {!iconOnlyRail && <span>Apps</span>}
            </button>
          </div>

          {!compact && (
            <div className="disp-rail-group disp-rail-bottom">
              {detached && (
                <button
                  type="button"
                  className={`disp-rail-btn ${paused ? "active" : ""}`}
                  title={paused ? "Resume live stream" : "Pause live stream"}
                  onClick={() => setPaused((p) => !p)}
                >
                  {paused ? <Play size={14} /> : <Pause size={14} />}
                </button>
              )}
              <button
                type="button"
                className={`disp-rail-btn ${inputOpen ? "active" : ""}`}
                title="Type text or open Deep Link"
                onClick={() => setInputOpen((v) => !v)}
              >
                <Keyboard size={15} />
                {!iconOnlyRail && <span>Input</span>}
              </button>
            </div>
          )}
        </aside>
      </div>

      {/* ── Toggleable Quick Text & Deep Link Command Strip ── */}
      {!compact && inputOpen && (
        <div className="disp-input-bar">
          <div className="disp-mode-pills">
            <button
              type="button"
              className={`disp-mode-btn ${inputMode === "text" ? "active" : ""}`}
              onClick={() => setInputMode("text")}
            >
              <Keyboard size={12} />
              Text
            </button>
            <button
              type="button"
              className={`disp-mode-btn ${inputMode === "url" ? "active" : ""}`}
              onClick={() => setInputMode("url")}
            >
              <Link2 size={12} />
              Deep Link / URL
            </button>
          </div>
          <input
            className="disp-cmd-input"
            value={inputVal}
            onChange={(e) => setInputVal(e.target.value)}
            placeholder={
              inputMode === "text"
                ? "Type ASCII text to inject into the focused Android input…"
                : "https://example.com or myapp://screen/detail"
            }
            onKeyDown={(e) => {
              if (e.key === "Enter") submitQuickInput();
            }}
          />
          <button
            type="button"
            className="btn-primary btn-sm"
            disabled={!inputVal.trim() || sending}
            onClick={submitQuickInput}
          >
            <Send size={12} />
            {inputMode === "text" ? "Send text" : "Open URL"}
          </button>
        </div>
      )}
    </div>
  );
}

export function Metrics({ id }: { id: string }) {
  const series = useRef<number[]>([]);
  const [data, error] = usePoll(
    async () => {
      const d = await studio("stats", id);
      series.current = [...series.current.slice(-31), d.cpu ?? 0];
      return d;
    },
    4000,
    [id],
  );
  const ramPct =
    data?.total > 0 ? Math.min(100, Math.round((data.ram / data.total) * 100)) : 0;
  return (
    <div className="metrics">
      {error ||
        (!data ? (
          <span>Sampling telemetry…</span>
        ) : (
          <>
            <span>CPU {data.cpu ?? "–"}%</span>
            <svg viewBox="0 0 96 24">
              <polyline
                fill="none"
                stroke="currentColor"
                strokeWidth="1.8"
                points={series.current
                  .map((n, i) => [i * 3, 22 - Math.min(100, n) * 0.2].join(","))
                  .join(" ")}
              />
            </svg>
            <span>
              RAM {data.ram} / {data.total} MB
            </span>
            <div className="progress-track">
              <div className="progress-fill" style={{ width: `${ramPct}%` }} />
            </div>
          </>
        ))}
    </div>
  );
}

export function Tools({ id }: { id: string }) {
  const [mode, select] = useState("Shell"),
    [query, set] = useState(""),
    [output, show] = useState(""),
    [runningCmd, setRunningCmd] = useState(false),
    [version, refresh] = useState(0);
  const [log, err] = usePoll(
    () =>
      mode === "Logcat"
        ? studio<string>("log", id)
        : mode === "Apps"
          ? studio<string>("apps", id)
          : Promise.resolve(""),
    mode === "Logcat" ? 2000 : 0,
    [mode, id, version],
  );
  const run = async (fn: Promise<unknown>) => {
    setRunningCmd(true);
    try {
      show(String((await fn) || "OK"));
      refresh((n) => n + 1);
    } catch (e) {
      show(String(e));
    } finally {
      setRunningCmd(false);
    }
  };
  const shell = (cmd: string) => run(invoke("adb_shell", { id, cmd }));
  const lines = (log || "")
    .split("\n")
    .filter((x) => x.toLowerCase().includes(query.toLowerCase()));
  return (
    <section className="desk">
      <div className="desk-section">
        <div className="tools">
          {["Shell", "Logcat", "Apps", "Clipboard", "Recording"].map((n) => (
            <button
              className={mode === n ? "active" : ""}
              key={n}
              onClick={() => {
                select(n);
                set("");
                show("");
              }}
            >
              {n}
            </button>
          ))}
        </div>
        {mode !== "Recording" && (
          <input
            value={query}
            onChange={(e) => set(e.target.value)}
            placeholder={
              mode === "Shell"
                ? "adb shell …"
                : mode === "Clipboard"
                  ? "Text"
                  : "Filter"
            }
            onKeyDown={(e) => {
              if (e.key === "Enter" && mode === "Shell" && query.trim())
                shell(query);
            }}
          />
        )}
        <div className="tools">
          {mode === "Shell" && (
            <button
              className="btn-primary"
              disabled={!query || runningCmd}
              onClick={() => shell(query)}
            >
              <Play /> {"Run"}
            </button>
          )}
          {mode === "Clipboard" &&
            ["get", "set"].map((direction) => (
              <button
                key={direction}
                disabled={runningCmd}
                onClick={() =>
                  run(invoke("clipboard_sync", { id, direction, text: query }))
                }
              >
                {direction}
              </button>
            ))}
          {mode === "Recording" && (
            <>
              <button
                disabled={runningCmd}
                onClick={() => run(invoke("start_screen_record", { id }))}
              >
                <Circle /> {"Record"}
              </button>
              <button
                disabled={runningCmd}
                onClick={() => run(invoke("stop_screen_record", { id }))}
              >
                <Square /> {"Stop and save"}
              </button>
            </>
          )}
          {mode === "Apps" && (
            <button
              className="btn-primary"
              disabled={runningCmd}
              onClick={async () => {
                const apkPath = await open({
                  filters: [{ name: "APK", extensions: ["apk"] }],
                });
                if (apkPath) run(invoke("install_apk", { id, apkPath }));
              }}
            >
              {"Install APK"}
            </button>
          )}
        </div>
        {runningCmd && (
          <div className="progress-track">
            <div className="progress-fill indeterminate" />
          </div>
        )}
        {mode === "Apps" &&
          lines
            .map((x) => x.replace(/^package:/, ""))
            .filter((p) => /^[A-Za-z0-9_.]+$/.test(p))
            .map((p) => (
              <div className="list-row" key={p}>
                <strong>{p}</strong>
                <div className="tools">
                  <button onClick={() => shell("dumpsys package " + p)}>
                    Info
                  </button>
                  {["clear", "uninstall"].map((op) => (
                    <button
                      key={op}
                      onClick={async () => {
                        if (await confirm(op + " " + p + "?"))
                          shell("pm " + op + " " + p);
                      }}
                    >
                      {op}
                    </button>
                  ))}
                </div>
              </div>
            ))}
        <pre>{err || (mode === "Logcat" ? lines.join("\n") : output)}</pre>
      </div>
    </section>
  );
}

export function Manage({
  device: d,
  pref,
  refresh,
}: {
  device: Device;
  pref: Preferences;
  refresh: () => void;
}) {
  const [form, set] = useState({ ...pref, name: d.display_name });
  const [hw, edit] = useState<Record<string, number | string>>({});
  const [hwRev, bumpHw] = useState(0);
  const [current, err] = usePoll(() => studio("resources", d.id), 0, [
    d.id,
    hwRev,
  ]);
  const [exporting, exportBusy] = useState(false);
  const [exportPct, setExportPct] = useState<number>(0);
  const [snapshot, name] = useState("baseline");
  const [result, show] = useState("");
  const [savingHw, setSavingHw] = useState(false);

  useEffect(() => {
    set({ ...pref, name: d.display_name });
  }, [d.id, d.display_name, pref.group, pref.tags, pref.favorite, pref.automatic]);

  const perform = async (p: Promise<unknown>, reloadHw = false) => {
    try {
      const data = await p;
      const msg = typeof data === "string" ? data : "Saved";
      show(msg);
      notify(msg, "success");
      if (reloadHw) {
        edit({});
        bumpHw((n) => n + 1);
      }
      refresh();
    } catch (e) {
      notify(e, "error");
    }
  };

  const curRam = parseNumericIni(current?.["hw.ramSize"]);
  const gpuOff = current?.["hw.gpu.enabled"] === "no";
  const highRam = curRam > 3072;
  const lowRam = curRam > 0 && curRam < 2048;
  const needsOptimize = current && (lowRam || highRam || gpuOff);

  const setHwNumber = (key: string, raw: string) => {
    edit((prev) => {
      const next = { ...prev };
      if (raw.trim() === "") {
        delete next[key];
      } else {
        const n = Number(raw);
        if (!Number.isNaN(n)) next[key] = n;
      }
      return next;
    });
  };

  return (
    <section className="desk">
      <div className="desk-section">
        <h3>{"General"}</h3>
        <div className="tools">
          {(["name", "group", "tags"] as const).map((k, i) => (
            <label key={k}>
              {["Name", "Group", "Tags"][i]}
              <input
                value={form[k] || ""}
                onChange={(e) => set({ ...form, [k]: e.target.value })}
              />
            </label>
          ))}
          <button
            title="Favorite"
            className={form.favorite ? "active" : ""}
            onClick={() => set({ ...form, favorite: !form.favorite })}
          >
            <Star />
          </button>
          <button
            className="btn-primary"
            onClick={() => perform(task("edit", d.id, form))}
          >
            {"Save"}
          </button>
        </div>
        <label className="checkbox-label">
          <input
            type="checkbox"
            checked={!!form.automatic}
            onChange={(e) => set({ ...form, automatic: e.target.checked })}
          />
          <span>
            {"Back up on stop and keep the latest three copies"}
          </span>
        </label>
        {result && <pre>{result}</pre>}
      </div>

      <div className="desk-section">
        <div
          style={{
            display: "flex",
            alignItems: "center",
            justifyContent: "space-between",
            flexWrap: "wrap",
            gap: 8,
          }}
        >
          <h3>{"Hardware & Performance"}</h3>
          <div className="preset-strip">
            {[
              { label: "Lean 2GB", ram: 2048, cpu: 2, gpu: "auto" },
              { label: "Balanced 2.5GB", ram: 2560, cpu: 2, gpu: "auto" },
              { label: "Heavy 4GB", ram: 4096, cpu: 4, gpu: "host" },
            ].map((p) => (
              <button
                key={p.label}
                className="btn-secondary btn-sm"
                disabled={!!d.port}
                onClick={() =>
                  edit({
                    ...hw,
                    "hw.ramSize": p.ram,
                    "hw.cpu.ncore": p.cpu,
                    "hw.gpu.mode": p.gpu,
                  })
                }
              >
                {p.label}
              </button>
            ))}
          </div>
        </div>

        {needsOptimize && (
          <div className="health-banner">
            <span className="health-banner-text">
              <AlertTriangle />
              <span>
                {highRam
                  ? `High RAM config (${curRam} MB uses ~${((curRam + 900) / 1024).toFixed(1)} GB host RAM)${gpuOff ? ", GPU disabled" : ""} — optimize to lean RAM & fast GPU.`
                  : `Low performance config detected (${lowRam ? `RAM ${curRam} MB` : ""}${lowRam && gpuOff ? ", " : ""}${gpuOff ? "GPU disabled" : ""}) — can cause slow boot or unresponsiveness.`}
              </span>
            </span>
            <button
              className="btn-warning btn-sm"
              disabled={!!d.port || savingHw}
              onClick={async () => {
                setSavingHw(true);
                await perform(task("optimize", d.id), true);
                setSavingHw(false);
              }}
            >
              <Zap /> Fix Recommended Settings
            </button>
          </div>
        )}

        {err && <div className="error-msg">{err}</div>}
        <div className="hardware">
          {Object.entries({
            "hw.cpu.ncore": "CPU Cores",
            "hw.ramSize": "RAM (MB)",
            "disk.dataPartition.size": "Disk (GB)",
            "hw.lcd.width": "Width",
            "hw.lcd.height": "Height",
            "hw.lcd.density": "DPI",
            "hw.lcd.vsync": "Hz",
          }).map(([k, title]) => {
            const rawPlaceholder = current?.[k]
              ? String(parseNumericIni(current[k]) || current[k])
              : "Default";
            return (
              <label key={k}>
                {title}
                <input
                  type="number"
                  disabled={!!d.port}
                  value={hw[k] ?? ""}
                  placeholder={rawPlaceholder}
                  onChange={(e) => setHwNumber(k, e.target.value)}
                />
              </label>
            );
          })}
          <label>
            GPU ({current?.["hw.gpu.enabled"] === "no" ? "off" : "on"})
            <select
              disabled={!!d.port}
              value={
                hw["hw.gpu.mode"] ??
                (current?.["hw.gpu.enabled"] === "no"
                  ? "off"
                  : current?.["hw.gpu.mode"] || "auto")
              }
              onChange={(e) => edit({ ...hw, "hw.gpu.mode": e.target.value })}
            >
              {["auto", "host", "swiftshader_indirect", "swiftshader", "software", "off"].map(
                (v) => (
                  <option key={v} value={v}>
                    {v}
                  </option>
                ),
              )}
            </select>
          </label>
        </div>

        <div className="tools">
          <button
            className="btn-primary"
            disabled={!!d.port || !Object.keys(hw).length || savingHw}
            onClick={async () => {
              setSavingHw(true);
              await perform(task("resources", d.id, hw), true);
              setSavingHw(false);
            }}
          >
            {"Apply hardware"}
          </button>
          <button
            disabled={!!d.port || exporting}
            onClick={async () => {
              const path = await open({ directory: true });
              if (path) {
                exportBusy(true);
                setExportPct(0);
                const timer = setInterval(() => {
                  studio<{ percent: number }>("progress_detail")
                    .then((p) => {
                      if (p?.percent != null) setExportPct(p.percent);
                    })
                    .catch(() => {});
                }, 400);
                await perform(task("export", d.id, { path }));
                clearInterval(timer);
                exportBusy(false);
              }
            }}
          >
            {"Export backup"}
          </button>
          {!!d.port && (
            <small>
              {"Stop device before editing hardware or exporting"}
            </small>
          )}
        </div>

        {exporting && (
          <div className="op-banner">
            <div className="op-banner-row">
              <span className="op-banner-stage">
                <span className="spinner" /> Exporting backup archive…
              </span>
              <span className="op-banner-meta">{exportPct}%</span>
            </div>
            <div className="progress-track">
              <div
                className={`progress-fill ${exportPct > 0 ? "" : "indeterminate"}`}
                style={exportPct > 0 ? { width: `${exportPct}%` } : undefined}
              />
            </div>
            <div>
              <button
                className="btn-secondary btn-sm"
                onClick={() => studio("cancel")}
              >
                {"Cancel export"}
              </button>
            </div>
          </div>
        )}
      </div>

      <div className="desk-section">
        <h3>Snapshots</h3>
        <div className="tools">
          <input value={snapshot} onChange={(e) => name(e.target.value)} />
          {["list", "save", "load", "delete"].map((action) => (
            <button
              key={action}
              disabled={d.status !== "running"}
              onClick={async () => {
                if (
                  action === "list" ||
                  (await confirm(action + " " + snapshot + "?"))
                )
                  perform(task("snapshot", d.id, { name: snapshot, action }));
              }}
            >
              {action}
            </button>
          ))}
        </div>
      </div>
    </section>
  );
}

export function Library({
  refresh,
  settings,
}: {
  refresh: () => void;
  settings: () => void;
}) {
  const [version, bump] = useState(0),
    [name, set] = useState(""),
    [path, pick] = useState(""),
    [progress, report] = useState(""),
    [progressPct, setProgressPct] = useState<number | null>(null);
  const [info, err] = usePoll(() => studio("info"), 0, [version]);
  const [storage, e] = usePoll(() => studio<any[]>("storage"), 0, [version]);
  const [backups] = usePoll(() => studio<string[]>("backups"), 0, [version]);
  const [images, issue] = usePoll(() => studio<any[]>("images"), 0, [version]);
  const [config] = usePoll(() => invoke<any>("get_config"), 0, [version]);
  const [history] = usePoll(() => studio<string[]>("history"), 5000, []);

  const run = async (p: Promise<unknown>, label = "Working…") => {
    let unlisten: UnlistenFn | null = null;
    if (
      "__TAURI_INTERNALS__" in window &&
      "transformCallback" in (window as any).__TAURI_INTERNALS__
    ) {
      unlisten = await listen<{ package: string; line: string }>(
        "download-progress",
        (ev) => {
          const m = ev.payload.line.match(/(\d+)%/);
          if (m) setProgressPct(parseInt(m[1], 10));
          report(ev.payload.line);
        },
      );
    }
    const timer = setInterval(() => {
      studio<{ bytes: number; total: number; percent: number }>("progress_detail")
        .then((d) => {
          if (d?.bytes > 0) {
            report(`${gb(d.bytes)}${d.total > 0 ? ` / ${gb(d.total)}` : ""}`);
            if (d.total > 0) setProgressPct(d.percent);
          }
        })
        .catch(() => {});
    }, 500);
    report(label);
    setProgressPct(null);
    try {
      await p;
      refresh();
      bump((n) => n + 1);
      notify("Completed", "success");
    } catch (errMsg) {
      notify(errMsg, "error");
    } finally {
      unlisten?.();
      clearInterval(timer);
      report("");
      setProgressPct(null);
    }
  };

  const install = async (pkg: string) => {
    if (
      await confirm(
        "Install or update and accept the Android SDK license terms?" +
          "\n" +
          pkg,
      )
    )
      await run(
        invoke("install_system_image_cmd", { package: pkg }),
        `Installing ${pkg}…`,
      );
  };

  const installSdk = async () => {
    const dest =
      info?.sdkPath || info?.defaultSdkPath || "default Android SDK folder";
    if (
      await confirm(
        `Download and install Android SDK (command-line tools, platform-tools, emulator) to:\n${dest}\n\nAccept the Android SDK license terms?`,
      )
    ) {
      await run(
        studio("install_sdk", "", info?.sdkPath ? { path: info.sdkPath } : {}),
        "Installing Android SDK…",
      );
    }
  };

  type McpClient =
    | "claude-code"
    | "codex"
    | "opencode"
    | "cursor"
    | "vscode"
    | "antigravity"
    | "claude-desktop";

  const [showToken, setShowToken] = useState(false);
  const [mcpTab, setMcpTab] = useState<McpClient>("claude-code");

  const apiPort = config?.api_server_port || 8080;
  const apiToken = config?.api_token || "";
  const mcpUrl = `http://127.0.0.1:${apiPort}/mcp`;
  const exePath =
    info?.exePath || "C:\\Users\\You\\AppData\\Local\\Programs\\Soalth\\soalth.exe";
  const displayToken = showToken
    ? apiToken || "<your-token>"
    : apiToken
      ? `${apiToken.slice(0, 6)}••••••••${apiToken.slice(-4)}`
      : "<your-token>";

  const mcpClients: { id: McpClient; label: string; target: string }[] = [
    { id: "claude-code", label: "Claude Code", target: "Terminal CLI" },
    { id: "codex", label: "Codex", target: "~/.codex/config.toml" },
    { id: "opencode", label: "OpenCode", target: "opencode.json" },
    { id: "cursor", label: "Cursor", target: ".cursor/mcp.json" },
    { id: "vscode", label: "VS Code", target: ".vscode/mcp.json" },
    { id: "antigravity", label: "Antigravity", target: "mcp_config.json" },
    {
      id: "claude-desktop",
      label: "Claude Desktop",
      target: "claude_desktop_config.json",
    },
  ];

  const activeMcpClient =
    mcpClients.find((c) => c.id === mcpTab) || mcpClients[0];

  const buildMcpSnippet = (realToken: string) => {
    switch (mcpTab) {
      case "claude-code":
        return `claude mcp add --transport http soalth ${mcpUrl} --header "Authorization: Bearer ${realToken}"`;
      case "codex":
        return `[mcp_servers.soalth]\nurl = "${mcpUrl}"\nhttp_headers = { Authorization = "Bearer ${realToken}" }`;
      case "opencode":
        return JSON.stringify(
          {
            $schema: "https://opencode.ai/config.json",
            mcp: {
              soalth: {
                type: "remote",
                url: mcpUrl,
                enabled: true,
                headers: {
                  Authorization: `Bearer ${realToken}`,
                },
              },
            },
          },
          null,
          2,
        );
      case "vscode":
        return JSON.stringify(
          {
            servers: {
              soalth: {
                type: "http",
                url: mcpUrl,
                headers: {
                  Authorization: `Bearer ${realToken}`,
                },
              },
            },
          },
          null,
          2,
        );
      case "antigravity":
        return JSON.stringify(
          {
            mcpServers: {
              soalth: {
                serverUrl: mcpUrl,
                headers: {
                  Authorization: `Bearer ${realToken}`,
                },
              },
            },
          },
          null,
          2,
        );
      case "claude-desktop":
        return JSON.stringify(
          {
            mcpServers: {
              soalth: {
                command: exePath,
                args: ["--mcp-stdio"],
              },
            },
          },
          null,
          2,
        );
      case "cursor":
      default:
        return JSON.stringify(
          {
            mcpServers: {
              soalth: {
                url: mcpUrl,
                headers: {
                  Authorization: `Bearer ${realToken}`,
                },
              },
            },
          },
          null,
          2,
        );
    }
  };

  const sdkCount = info
    ? [info.sdk, info.adb, info.emulator].filter(Boolean).length
    : 0;
  const sdkAllReady = sdkCount === 3;

  const parsePkg = (pkg: string) => {
    const parts = pkg.split(";");
    const api = parts[1]?.replace("android-", "API ") || "";
    const tag = parts[2]?.replace(/_/g, " ") || "";
    const abi = parts[3] || "";
    return { api, tag, abi };
  };

  return (
    <section className="ws-root">
      {info && !sdkAllReady && (
        <aside className="ws-setup-banner">
          <div className="ws-setup-head">
            <div className="ws-setup-head-main">
              <AlertTriangle size={16} />
              <div>
                <strong>Android SDK setup required</strong>
                <span>
                  Install the Android SDK automatically or configure an existing
                  folder to launch virtual devices.
                </span>
              </div>
            </div>
            <button
              type="button"
              className="btn-primary btn-sm ws-setup-cta"
              disabled={!!progress}
              onClick={installSdk}
            >
              <Download size={13} />
              Install Android SDK
            </button>
          </div>
          <div className="ws-setup-steps">
            <div className={`ws-step ${info.sdk ? "done" : ""}`}>
              <span className="ws-step-num">01</span>
              <span>
                Click Install Android SDK above, or select an existing SDK
                folder in Settings.
              </span>
            </div>
            <div className={`ws-step ${info.adb && info.emulator ? "done" : ""}`}>
              <span className="ws-step-num">02</span>
              <span>
                Command-line tools, platform-tools, and emulator install
                automatically.
              </span>
            </div>
            <div className="ws-step">
              <span className="ws-step-num">03</span>
              <span>Click New device to fetch an Android image at full speed.</span>
            </div>
          </div>
        </aside>
      )}

      {progress && (
        <div className="op-banner ws-op-banner">
          <div className="op-banner-row">
            <span className="op-banner-stage">
              <span className="spinner" /> {progress}
            </span>
            <span className="op-banner-meta">
              {progressPct !== null ? `${progressPct}%` : ""}
            </span>
          </div>
          <div className="progress-track lg">
            <div
              className={`progress-fill ${progressPct === null ? "indeterminate" : ""}`}
              style={
                progressPct !== null ? { width: `${progressPct}%` } : undefined
              }
            />
          </div>
          <div>
            <button
              className="btn-secondary btn-sm"
              onClick={() => studio("cancel")}
            >
              {"Cancel"}
            </button>
          </div>
        </div>
      )}

      {err || issue || e ? (
        <div className="error-msg">{err || issue || e}</div>
      ) : null}

      {info && (
        <>
          {/* ── Top 4-Tile Hardware & Runtime Strip ── */}
          <div className="ws-kpi-grid">
            <div className="ws-kpi-card">
              <div className="ws-kpi-label">
                <Cpu size={13} />
                <span>Host ABI</span>
              </div>
              <div className="ws-kpi-value">{info.abi}</div>
              <div className="ws-kpi-sub">Native virtualization target</div>
            </div>

            <div className="ws-kpi-card">
              <div className="ws-kpi-label">
                <HardDrive size={13} />
                <span>Free Storage</span>
              </div>
              <div className="ws-kpi-value">{gb(info.free)}</div>
              <div className="ws-kpi-sub">Available on device library volume</div>
            </div>

            <div className="ws-kpi-card">
              <div className="ws-kpi-label">
                <Package size={13} />
                <span>SDK Engine</span>
              </div>
              <div className="ws-kpi-value">
                {sdkAllReady ? "Ready" : `${sdkCount} / 3`}
              </div>
              <div className="ws-kpi-dots">
                <span className={`ws-dot-chip ${info.sdk ? "ok" : "miss"}`}>
                  {info.sdk ? <CheckCircle2 size={11} /> : <AlertTriangle size={11} />}
                  CLI
                </span>
                <span className={`ws-dot-chip ${info.adb ? "ok" : "miss"}`}>
                  {info.adb ? <CheckCircle2 size={11} /> : <AlertTriangle size={11} />}
                  ADB
                </span>
                <span className={`ws-dot-chip ${info.emulator ? "ok" : "miss"}`}>
                  {info.emulator ? <CheckCircle2 size={11} /> : <AlertTriangle size={11} />}
                  EMU
                </span>
              </div>
            </div>

            <div className="ws-kpi-card">
              <div className="ws-kpi-label">
                <Server size={13} />
                <span>API &amp; MCP Server</span>
              </div>
              <div className="ws-kpi-row">
                <span className={`ws-api-state ${info.api ? "online" : ""}`}>
                  <span className="ws-api-dot" />
                  {info.api ? "Online" : "Offline"}
                </span>
                <button
                  className={`btn-sm ${info.api ? "btn-secondary" : "btn-primary"}`}
                  onClick={() =>
                    run(
                      invoke(info.api ? "stop_api_server" : "start_api_server", {
                        port: config?.api_server_port,
                      }),
                    )
                  }
                >
                  {info.api ? "Stop" : "Start"}
                </button>
              </div>
              <div className="ws-kpi-sub">
                127.0.0.1:{apiPort}/mcp
              </div>
            </div>
          </div>

          {/* ── Asymmetric 2-Column Studio Workbench ── */}
          <div className="ws-grid">
            {/* Left Primary Column: SDK Toolchain + System Images + Storage */}
            <div className="ws-col">
              <div className="ws-card">
                <div className="ws-card-head">
                  <div>
                    <h3>SDK Toolchain &amp; System Images</h3>
                    <p>Manage Android command-line binaries and cached OS images</p>
                  </div>
                  <button className="btn-secondary btn-sm" onClick={settings}>
                    <SlidersHorizontal size={13} />
                    {"Configure SDK"}
                  </button>
                </div>

                <div className="ws-action-row">
                  {!info.sdk && (
                    <button
                      className="btn-secondary btn-sm"
                      disabled={!!progress}
                      onClick={() => install("cmdline-tools;latest")}
                    >
                      <Download size={13} />
                      {"Install cmdline-tools"}
                    </button>
                  )}
                  {["platform-tools", "emulator"].map((pkg, i) => (
                    <button
                      key={pkg}
                      className="btn-secondary btn-sm"
                      disabled={!!progress}
                      onClick={() => install(pkg)}
                    >
                      {info[i ? "emulator" : "adb"] ? (
                        <RefreshCw size={13} />
                      ) : (
                        <Download size={13} />
                      )}
                      {info[i ? "emulator" : "adb"] ? "Update" : "Install"}{" "}
                      {pkg}
                    </button>
                  ))}
                  {info.repairTools && (
                    <button
                      className="btn-primary btn-sm"
                      disabled={!!progress}
                      onClick={() => run(studio("repair_tools"), "Repairing SDK…")}
                    >
                      <Wrench size={13} />
                      {"Repair SDK layout"}
                    </button>
                  )}
                  {!info.sdk && (
                    <button
                      className="btn-secondary btn-sm"
                      disabled={!!progress}
                      onClick={async () => {
                        const source = await open({
                          directory: true,
                          title:
                            "Unpacked command-line tools folder (contains bin and lib)",
                        });
                        if (!source) return;
                        const dest = await open({
                          directory: true,
                          title: "Choose SDK root",
                        });
                        if (!dest) return;
                        await run(
                          studio("bootstrap", "", { source, dest }).then(() =>
                            invoke("set_sdk_path", { path: dest }),
                          ),
                          "Installing CLI tools…",
                        );
                      }}
                    >
                      <FolderInput size={13} />
                      {"Install command-line tools from folder"}
                    </button>
                  )}
                </div>

                <div className="ws-sub-label">Installed System Images</div>
                {images && images.length > 0 ? (
                  <div className="ws-table">
                    {images.map((x) => {
                      const meta = parsePkg(x.package);
                      return (
                        <div className="ws-row" key={x.package}>
                          <div className="ws-row-main">
                            <div className="ws-row-badges">
                              {meta.api && (
                                <span className="ws-badge-accent">{meta.api}</span>
                              )}
                              {meta.abi && (
                                <span className="ws-badge">{meta.abi}</span>
                              )}
                              {meta.tag && (
                                <span className="ws-badge">{meta.tag}</span>
                              )}
                            </div>
                            <code className="ws-row-code">{x.package}</code>
                          </div>
                          <span className="ws-size-pill">{gb(x.size)}</span>
                          <div className="ws-row-actions">
                            <button
                              className="btn-secondary btn-sm"
                              onClick={() => install(x.package)}
                            >
                              {"Update"}
                            </button>
                            <button
                              className="btn-ghost btn-sm ws-btn-danger"
                              onClick={async () => {
                                if (await confirm("Uninstall " + x.package + "?"))
                                  run(
                                    studio("uninstall", "", x.package),
                                    `Uninstalling ${x.package}…`,
                                  );
                              }}
                            >
                              {"Uninstall"}
                            </button>
                          </div>
                        </div>
                      );
                    })}
                  </div>
                ) : (
                  <div className="ws-empty-inline">
                    No system images cached yet. Create a device to download via the
                    8-thread engine.
                  </div>
                )}
              </div>

              <div className="ws-card">
                <div className="ws-card-head">
                  <div>
                    <h3>{"Storage & recovery"}</h3>
                    <p>Import compressed backups, adopt Android Studio AVDs, or purge trash</p>
                  </div>
                </div>

                <div className="ws-path-bar">
                  <code title={info.library}>{info.library}</code>
                  <button
                    className="btn-ghost btn-sm"
                    onClick={() =>
                      navigator.clipboard
                        .writeText(info.library || "")
                        .then(() => notify("Library path copied", "success"))
                        .catch(() => {})
                    }
                  >
                    <Copy size={12} />
                    Copy
                  </button>
                </div>

                <div className="ws-action-row">
                  <button
                    className="btn-secondary btn-sm"
                    onClick={async () => {
                      const p = await open({
                        filters: [{ name: "Backup", extensions: ["gz"] }],
                      });
                      if (p) pick(p);
                    }}
                  >
                    <ArchiveRestore size={13} />
                    {"Open backup"}
                  </button>
                  <button
                    className="btn-secondary btn-sm"
                    onClick={async () => {
                      const p = await open({ directory: true });
                      if (p) pick(p);
                    }}
                  >
                    <FolderInput size={13} />
                    Android Studio AVD
                  </button>
                  <button
                    className="btn-secondary btn-sm ws-btn-danger"
                    onClick={async () => {
                      if (await confirm("Permanently empty device trash?"))
                        run(studio("purge"), "Emptying trash…");
                    }}
                  >
                    <Trash2 size={13} />
                    {"Empty trash"}
                  </button>
                </div>

                {path && (
                  <div className="ws-import-box">
                    <code>{path}</code>
                    <div className="ws-action-row">
                      <input
                        className="ws-input"
                        placeholder="New device name"
                        value={name}
                        onChange={(e) => set(e.target.value)}
                      />
                      <button
                        className="btn-primary btn-sm"
                        disabled={!name}
                        onClick={() =>
                          run(
                            task("import", "", { name, path }),
                            `Importing ${name}…`,
                          )
                        }
                      >
                        {"Import copy"}
                      </button>
                    </div>
                  </div>
                )}

                {backups && backups.length > 0 && (
                  <div className="ws-table">
                    {backups.map((p) => (
                      <div className="ws-row" key={p}>
                        <div className="ws-row-main">
                          <strong>{p.split(/[\\/]/).pop()}</strong>
                        </div>
                        <button
                          className="btn-secondary btn-sm"
                          onClick={() => {
                            pick(p);
                            set("");
                          }}
                        >
                          {"Restore backup"}
                        </button>
                      </div>
                    ))}
                  </div>
                )}

                {storage && storage.length > 0 && (
                  <div className="ws-table">
                    {storage.map((x) => (
                      <div key={x.path} className="ws-row">
                        <div className="ws-row-main">
                          <strong>{x.name}</strong>
                          <span className="ws-row-meta">
                            {x.managed
                              ? "Managed AVD"
                              : x.trash
                                ? "In trash"
                                : "External AVD"}
                          </span>
                        </div>
                        <span className="ws-size-pill">{gb(x.size)}</span>
                        <div className="ws-row-actions">
                          {x.local && !x.managed && (
                            <button
                              className="btn-secondary btn-sm"
                              onClick={() => run(task("recover", x.name))}
                            >
                              {"Register"}
                            </button>
                          )}
                          {!x.managed && (
                            <button
                              className="btn-secondary btn-sm"
                              onClick={() => {
                                pick(x.path);
                                set(x.name.replace(/\.avd$/, ""));
                              }}
                            >
                              {x.trash ? "Recover" : "Import"}
                            </button>
                          )}
                        </div>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            </div>

            {/* Right Column: MCP & API Server + Activity Console */}
            <div className="ws-col">
              <div className="ws-card">
                <div className="ws-card-head">
                  <div>
                    <div className="ws-mcp-title-row">
                      <h3>MCP &amp; API Server</h3>
                      <span className="ws-badge-accent">
                        {info.mcpTools ?? 29} tools · {info.mcpResources ?? 4} resources
                      </span>
                    </div>
                    <p>
                      Connect Claude Code, Codex, OpenCode, Cursor, VS Code, or
                      Antigravity over Streamable HTTP or <code>--mcp-stdio</code>
                    </p>
                  </div>
                  <Plug size={15} className="ws-head-icon" />
                </div>

                <div className="ws-path-bar">
                  <code title={mcpUrl}>{mcpUrl}</code>
                  <button
                    className="btn-ghost btn-sm"
                    onClick={() =>
                      navigator.clipboard
                        .writeText(mcpUrl)
                        .then(() => notify("MCP endpoint copied", "success"))
                        .catch(() => {})
                    }
                  >
                    <Copy size={12} />
                    Copy URL
                  </button>
                </div>

                <div className="ws-token-box">
                  <KeyRound size={12} className="ws-token-icon" />
                  <code>
                    {showToken
                      ? apiToken || "Not generated"
                      : apiToken
                        ? "•".repeat(24)
                        : "Not generated"}
                  </code>
                  <div className="ws-token-actions">
                    <button
                      className="btn-ghost btn-sm"
                      title={showToken ? "Hide token" : "Reveal token"}
                      onClick={() => setShowToken((v) => !v)}
                    >
                      {showToken ? <EyeOff size={13} /> : <Eye size={13} />}
                    </button>
                    <button
                      className="btn-secondary btn-sm"
                      onClick={() =>
                        navigator.clipboard
                          .writeText(apiToken)
                          .then(() => notify("API token copied", "success"))
                          .catch((errCopy) => notify(errCopy, "error"))
                      }
                    >
                      <Copy size={12} />
                      {"Copy token"}
                    </button>
                  </div>
                </div>

                <div className="ws-mcp-tabs" role="tablist" aria-label="MCP client config">
                  {mcpClients.map((client) => (
                    <button
                      key={client.id}
                      type="button"
                      role="tab"
                      aria-selected={mcpTab === client.id}
                      className={`ws-mcp-tab ${mcpTab === client.id ? "active" : ""}`}
                      onClick={() => setMcpTab(client.id)}
                    >
                      {client.label}
                    </button>
                  ))}
                </div>

                <div className="ws-mcp-meta-row">
                  <code className="ws-mcp-target">{activeMcpClient.target}</code>
                  <button
                    type="button"
                    className="btn-secondary btn-sm"
                    onClick={() =>
                      navigator.clipboard
                        .writeText(buildMcpSnippet(apiToken || "<your-token>"))
                        .then(() =>
                          notify(`${activeMcpClient.label} MCP config copied`, "success"),
                        )
                        .catch((errCopy) => notify(errCopy, "error"))
                    }
                  >
                    <Copy size={12} />
                    Copy config
                  </button>
                </div>

                <pre className="ws-mcp-code">{buildMcpSnippet(displayToken)}</pre>
              </div>

              <div className="ws-card ws-activity-card">
                <div className="ws-card-head">
                  <div>
                    <h3>{"Activity"}</h3>
                    <p>Recent lifecycle, SDK, and provisioning events</p>
                  </div>
                  <Terminal size={15} className="ws-head-icon" />
                </div>
                <pre className="ws-console">
                  {history?.length
                    ? history.join("\n")
                    : "No activity recorded yet."}
                </pre>
              </div>
            </div>
          </div>
        </>
      )}
    </section>
  );
}

export function Gallery({ id }: { id: string }) {
  const [items, err] = usePoll(() => studio<any[]>("gallery", id), 0, [id]);
  const [preview, show] = useState("");
  return (
    <section className="desk">
      <div className="desk-section">
        <h3>{"Captures"}</h3>
        {err ? (
          <div className="error-msg">{err}</div>
        ) : !items?.length ? (
          <small>
            {"No screenshots or recordings yet."}
          </small>
        ) : (
          items.map((x) => (
            <div className="list-row" key={x.path}>
              <strong>{x.file}</strong>
              <span className="tag-pill">{(x.size / 1048576).toFixed(2)} MB</span>
              {x.file.endsWith(".png") && (
                <button
                  className="btn-secondary btn-sm"
                  onClick={() =>
                    studio<string>("preview", "", x.file)
                      .then(show)
                      .catch((e) => notify(e, "error"))
                  }
                >
                  {"Preview"}
                </button>
              )}
            </div>
          ))
        )}
        {preview && (
          <div className="monitor">
            <img alt="capture" src={"data:image/png;base64," + preview} />
          </div>
        )}
      </div>
    </section>
  );
}
