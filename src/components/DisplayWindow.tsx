import { useEffect, useState, useCallback, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  Pin,
  Minus,
  X,
  Play,
  RotateCcw,
  OctagonX,
  CheckCircle2,
  AlertCircle,
  Info,
} from "lucide-react";
import { Screen, type StreamTelemetry } from "./Studio";
import type { Device } from "./DeviceCard";
import { studio, task, ToastKind } from "../workspace";

type ToastItem = { text: string; kind: ToastKind };

export default function DisplayWindow() {
  const params = new URLSearchParams(window.location.search);
  const id = params.get("id") || "";
  const initialName = params.get("name") || id || "Android Device";
  const initialPort = Number(params.get("port") || 0);

  const [theme, setTheme] = useState(localStorage.theme || "dark");
  const [pinned, setPinned] = useState(false);
  const [device, setDevice] = useState<Device | null>(null);
  const [busyAction, setBusyAction] = useState<"" | "start" | "restart" | "stop">("");
  const [emuError, setEmuError] = useState<string | null>(null);
  const [bootSince, setBootSince] = useState<number | null>(null);
  const [nowSec, setNowSec] = useState(() => Math.floor(Date.now() / 1000));
  const [toast, setToast] = useState<ToastItem | null>(null);
  const [telemetry, setTelemetry] = useState<StreamTelemetry | null>(null);
  const toastTimer = useRef(0);

  const showToast = useCallback((text: string, kind: ToastKind = "info") => {
    setToast({ text, kind });
    clearTimeout(toastTimer.current);
    toastTimer.current = window.setTimeout(
      () => setToast(null),
      kind === "error" ? 6000 : 2800,
    );
  }, []);

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    document.documentElement.style.colorScheme =
      theme === "light" ? "light" : "dark";
  }, [theme]);

  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key === "theme" && e.newValue) setTheme(e.newValue);
    };
    const onFeedback = (e: Event) => {
      const detail = (e as CustomEvent).detail;
      if (detail && typeof detail === "object" && "text" in detail) {
        showToast(detail.text, detail.kind || "info");
      } else {
        showToast(String(detail), "info");
      }
    };
    window.addEventListener("storage", onStorage);
    window.addEventListener("feedback", onFeedback);
    return () => {
      window.removeEventListener("storage", onStorage);
      window.removeEventListener("feedback", onFeedback);
    };
  }, [showToast]);

  const statusInFlightRef = useRef(false);
  const lastDeviceJsonRef = useRef("");

  const loadStatus = useCallback(async () => {
    if (!id || statusInFlightRef.current) return;
    statusInFlightRef.current = true;
    try {
      const list = await invoke<Device[]>("list_devices");
      const found = list.find((d) => d.id === id) || null;
      const json = JSON.stringify(found);
      if (json !== lastDeviceJsonRef.current) {
        lastDeviceJsonRef.current = json;
        setDevice(found);
      }
    } catch {
      // Ignore transient polling failures
    } finally {
      statusInFlightRef.current = false;
    }
  }, [id]);

  useEffect(() => {
    loadStatus();
    const timer = window.setInterval(() => {
      if (!document.hidden) loadStatus();
    }, 4000);
    const onVisChange = () => {
      if (!document.hidden) loadStatus();
    };
    document.addEventListener("visibilitychange", onVisChange);
    let unlisten: UnlistenFn | null = null;
    let closed = false;
    const hasTauri =
      "__TAURI_INTERNALS__" in window &&
      "transformCallback" in (window as any).__TAURI_INTERNALS__;
    if (hasTauri) {
      listen("devices-changed", () => {
        if (!closed) loadStatus();
      })
        .then((fn) => {
          if (closed) fn();
          else unlisten = fn;
        })
        .catch(() => {});
    }
    return () => {
      closed = true;
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisChange);
      if (unlisten) unlisten();
    };
  }, [loadStatus]);

  const displayName = device?.display_name || initialName;
  const status = device?.status || (initialPort ? "booting" : "stopped");
  const port = device ? device.port : initialPort;
  const isTransitioning = ["starting", "booting", "stopping"].includes(status);
  const isStuckActive = port > 0 && ["offline", "unresponsive"].includes(status);

  useEffect(() => {
    if (isTransitioning) {
      setBootSince((prev) => prev ?? Math.floor(Date.now() / 1000));
    } else {
      setBootSince(null);
    }
  }, [isTransitioning]);

  useEffect(() => {
    if (!bootSince) return;
    const tmr = window.setInterval(
      () => setNowSec(Math.floor(Date.now() / 1000)),
      1000,
    );
    return () => window.clearInterval(tmr);
  }, [bootSince]);

  useEffect(() => {
    let active = true;
    if (!id || !["offline", "unresponsive", "failed"].includes(status)) {
      setEmuError(null);
      return;
    }
    studio<{ summary?: string | null }>("emu_log", id)
      .then((res) => {
        if (active && res && typeof res === "object" && res.summary) {
          setEmuError(res.summary);
        }
      })
      .catch(() => {});
    return () => {
      active = false;
    };
  }, [id, status]);

  const togglePin = async () => {
    const next = !pinned;
    setPinned(next);
    try {
      await getCurrentWindow().setAlwaysOnTop(next);
      showToast(next ? "Pinned on top" : "Unpinned", "info");
    } catch {
      // Non-Tauri browser preview fallback
    }
  };

  const minimizeWin = () => {
    try {
      getCurrentWindow().minimize().catch(() => {});
    } catch {}
  };

  const closeWin = () => {
    try {
      getCurrentWindow().close().catch(() => window.close());
    } catch {
      window.close();
    }
  };

  const handleStart = async (opts: { coldBoot?: boolean; restart?: boolean } = {}) => {
    if (!id || busyAction) return;
    setBusyAction(opts.restart ? "restart" : "start");
    try {
      await task("start", id, {
        headless: false,
        cold_boot: !!opts.coldBoot,
        restart: !!opts.restart,
      });
      await loadStatus();
    } catch (e) {
      showToast(String(e), "error");
    } finally {
      setBusyAction("");
    }
  };

  const handleForceStop = async () => {
    if (!id || busyAction === "stop") return;
    setBusyAction("stop");
    try {
      await task("stop", id, { force: true });
      await loadStatus();
    } catch (e) {
      showToast(String(e), "error");
    } finally {
      setBusyAction("");
    }
  };

  const elapsed = bootSince ? Math.max(0, nowSec - bootSince) : 0;

  const statusKind =
    status === "running"
      ? "running"
      : isTransitioning
        ? "busy"
        : ["failed", "unresponsive", "offline"].includes(status)
          ? "error"
          : "stopped";

  const telemetryLabel =
    status === "running" && telemetry?.live
      ? [
          telemetry.engine === "gpu"
            ? "GPU"
            : telemetry.engine === "h264"
              ? "H264"
              : telemetry.engine === "raw"
                ? "RAW"
                : null,
          telemetry.reconnecting
            ? "Reconnecting"
            : telemetry.fps !== null
              ? telemetry.idle
                ? "Idle"
                : `${telemetry.fps} FPS`
              : null,
          telemetry.latencyMs !== null && !telemetry.reconnecting
            ? telemetry.latencyKind === "input"
              ? `Touch ${telemetry.latencyMs}ms`
              : `${telemetry.latencyMs}ms`
            : null,
        ]
          .filter(Boolean)
          .join(" · ")
      : "";

  const telemetryTitle =
    telemetry?.latencyKind === "input"
      ? `Input round-trip: ${telemetry.latencyMs} ms${telemetry.inputEngine ? ` (${telemetry.inputEngine})` : ""}`
      : telemetry?.latencyMs != null
        ? `Frame paint latency: ${telemetry.latencyMs} ms`
        : undefined;

  const startDrag = (e: React.MouseEvent<HTMLElement>) => {
    if (e.button !== 0) return;
    if ((e.target as HTMLElement)?.closest("button")) return;
    try {
      getCurrentWindow().startDragging().catch(() => {});
    } catch {}
  };

  return (
    <div className="app dw-root" data-theme={theme}>
      {/* Single Minimalist Draggable Chrome Bar */}
      <header
        className="dw-titlebar"
        data-tauri-drag-region
        onMouseDown={startDrag}
      >
        <div className="dw-title-left" data-tauri-drag-region>
          <span
            className={`status-dot ${statusKind}`}
            title={`Status: ${status}`}
          />
          <span className="dw-device-name" data-tauri-drag-region>
            {displayName}
          </span>
          {telemetryLabel && (
            <span
              className={`dw-telemetry ${telemetry?.engine === "gpu" ? "gpu" : ""}`}
              title={telemetryTitle}
              data-tauri-drag-region
            >
              {telemetryLabel}
            </span>
          )}
        </div>

        <div className="dw-win-controls">
          <button
            type="button"
            className={`dw-win-btn ${pinned ? "active" : ""}`}
            title={pinned ? "Unpin always on top" : "Pin always on top"}
            onClick={togglePin}
          >
            <Pin size={12.5} />
          </button>
          <button
            type="button"
            className="dw-win-btn"
            title="Minimize"
            onClick={minimizeWin}
          >
            <Minus size={12.5} />
          </button>
          <button
            type="button"
            className="dw-win-btn dw-win-close"
            title="Close window (keeps device running)"
            onClick={closeWin}
          >
            <X size={13.5} />
          </button>
        </div>
      </header>

      <main className="dw-body">
        {status === "running" ? (
          <Screen id={id} port={port} detached onTelemetry={setTelemetry} />
        ) : isTransitioning ? (
          <div className="dw-boot-stage">
            <div className="dw-boot-card">
              <div className="dw-boot-head">
                <span className="spinner" />
                <strong>
                  {status === "stopping"
                    ? "Stopping…"
                    : status === "starting"
                      ? "Starting emulator…"
                      : "Booting Android…"}
                </strong>
              </div>
              <div className="progress-track lg">
                <div className="progress-fill indeterminate" />
              </div>
              <span className="dw-boot-sub">
                {displayName}
                {port > 0 ? ` · :${port}` : ""}
                {elapsed > 0 ? ` · ${elapsed}s` : ""}
              </span>
              {elapsed >= 25 && status !== "stopping" && (
                <div className="dw-boot-actions">
                  <button
                    type="button"
                    className="btn-danger btn-sm"
                    disabled={busyAction === "stop"}
                    onClick={handleForceStop}
                  >
                    <OctagonX size={13} />
                    Force Stop
                  </button>
                </div>
              )}
            </div>
          </div>
        ) : isStuckActive ? (
          <div className="dw-boot-stage">
            <div className="dw-boot-card">
              <strong>Device is {status}</strong>
              <span className="dw-boot-sub">
                Emulator on :{port} is not responding to ADB.
              </span>
              {emuError && <div className="dw-boot-error">{emuError}</div>}
              <div className="dw-boot-actions">
                <button
                  type="button"
                  className="btn-primary btn-sm"
                  disabled={!!busyAction}
                  onClick={() => handleStart({ restart: true })}
                >
                  <RotateCcw size={13} />
                  {busyAction === "restart" ? "Restarting…" : "Restart device"}
                </button>
                <button
                  type="button"
                  className="btn-danger btn-sm"
                  disabled={!!busyAction}
                  onClick={handleForceStop}
                >
                  <OctagonX size={13} />
                  {busyAction === "stop" ? "Stopping…" : "Force Stop"}
                </button>
              </div>
            </div>
          </div>
        ) : (
          <div className="dw-boot-stage">
            <div className="dw-boot-card">
              <strong>
                {status === "failed" ? "Failed to start" : `Device is ${status}`}
              </strong>
              <span className="dw-boot-sub">
                {status === "failed"
                  ? `${displayName} exited before boot completed.`
                  : `Start ${displayName} to stream the live screen.`}
              </span>
              {emuError && <div className="dw-boot-error">{emuError}</div>}
              <div className="dw-boot-actions">
                <button
                  type="button"
                  className="btn-primary btn-sm"
                  disabled={!!busyAction}
                  onClick={() => handleStart({})}
                >
                  <Play size={13} />
                  {busyAction === "start" ? "Starting…" : "Start device"}
                </button>
                {status === "failed" && (
                  <button
                    type="button"
                    className="btn-secondary btn-sm"
                    disabled={!!busyAction}
                    onClick={() => handleStart({ coldBoot: true })}
                  >
                    <RotateCcw size={13} />
                    Cold Boot
                  </button>
                )}
              </div>
            </div>
          </div>
        )}
      </main>

      {toast && (
        <div
          className={`toast dw-toast ${toast.kind}`}
          role="status"
          onClick={() => setToast(null)}
        >
          {toast.kind === "success" ? (
            <CheckCircle2 />
          ) : toast.kind === "error" ? (
            <AlertCircle />
          ) : (
            <Info />
          )}
          <span className="toast-text">{toast.text}</span>
        </div>
      )}
    </div>
  );
}
