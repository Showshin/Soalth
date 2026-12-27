import { notify } from "../workspace";
import {
  MapPin,
  Folder,
  Lock,
  Unlock,
  HardDrive,
  Magnet,
  Package,
  EyeOff,
  Camera,
  Shield,
  Copy,
} from "lucide-react";
import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";

interface Props {
  device_id: string;
  device_port?: number;
  onOpenFiles?: () => void;
  rootEnabled?: boolean;
  writableSystem?: boolean;
  onRootToggle?: () => Promise<boolean>;
  onWritableToggle?: () => Promise<boolean>;
}

type ActionState = "idle" | "loading" | "done" | "error";

export default function QuickActions({
  device_id,
  device_port,
  onOpenFiles,
  rootEnabled,
  writableSystem,
  onRootToggle,
  onWritableToggle,
}: Props) {
  const [states, setStates] = useState<Record<string, ActionState>>({});
  const [stateMsg, setStateMsg] = useState<Record<string, string>>({});
  const [gpsOpen, setGpsOpen] = useState(false);
  const [gpsLat, setGpsLat] = useState("21.0285");
  const [gpsLon, setGpsLon] = useState("105.8542");
  const [magiskResult, setMagiskResult] = useState<string | null>(null);

  const mark = (key: string, s: ActionState, msg = "") => {
    setStates((prev) => ({ ...prev, [key]: s }));
    setStateMsg((prev) => ({ ...prev, [key]: msg }));
    if (s === "done") setTimeout(() => mark(key, "idle"), 2000);
    if (s === "error") setTimeout(() => mark(key, "idle"), 4500);
  };

  const act = async (
    key: string,
    cmd: string,
    args?: Record<string, unknown>,
  ) => {
    mark(key, "loading");
    try {
      const result = await invoke<string>(cmd, { id: device_id, ...args });
      mark(key, "done", typeof result === "string" ? result : "");
    } catch (e: any) {
      mark(key, "error", e?.message ?? String(e));
    }
  };

  const handleGps = async () => {
    const lat = parseFloat(gpsLat);
    const lon = parseFloat(gpsLon);
    if (isNaN(lat) || isNaN(lon)) return;
    mark("gps", "loading");
    try {
      await invoke("gps_set", { id: device_id, lat, lon });
      mark("gps", "done");
      notify(`GPS set to ${lat}, ${lon}`, "success");
      setGpsOpen(false);
    } catch (e) {
      mark("gps", "error");
      notify(e, "error");
    }
  };

  const handleMagiskRoot = async () => {
    mark("magisk", "loading");
    try {
      const result = await invoke<string>("root_with_magisk", {
        id: device_id,
      });
      setMagiskResult(result);
      mark("magisk", "done");
    } catch (e: any) {
      setMagiskResult(`Error: ${e?.message ?? String(e)}`);
      mark("magisk", "error");
    }
  };

  const btnClass = (key: string, activeClass = "") => {
    const s = states[key] || "idle";
    return [
      "qa-btn",
      s === "loading" ? "loading" : "",
      s === "done" ? "done" : "",
      s === "error" ? "recording" : "",
      activeClass,
    ]
      .filter(Boolean)
      .join(" ");
  };

  const adbSerial = device_port ? `emulator-${device_port}` : null;

  return (
    <div>
      <div className="quick-actions">
        <button
          className={btnClass("gps")}
          onClick={() => setGpsOpen(true)}
          title="Mock GPS location"
        >
          <MapPin /> GPS
        </button>

        <button className="qa-btn" onClick={onOpenFiles} title="File Explorer">
          <Folder /> {"Files"}
        </button>

        {onRootToggle !== undefined && (
          <button
            className={btnClass("root", rootEnabled ? "active-flag" : "")}
            onClick={async () => {
              mark("root", "loading");
              const ok = onRootToggle ? await onRootToggle() : false;
              mark("root", ok ? "done" : "error");
            }}
          >
            {rootEnabled ? <Unlock /> : <Lock />}
            {rootEnabled ? "Unroot" : "ADB Root"}
          </button>
        )}

        {onWritableToggle !== undefined && (
          <button
            className={btnClass(
              "writable",
              writableSystem ? "active-flag" : "",
            )}
            onClick={async () => {
              mark("writable", "loading");
              const ok = onWritableToggle ? await onWritableToggle() : false;
              mark("writable", ok ? "done" : "error");
            }}
          >
            <HardDrive />
            {writableSystem ? "System RW" : "System RO"}
          </button>
        )}

        <button className={btnClass("magisk")} onClick={handleMagiskRoot}>
          <Magnet /> Magisk Root
        </button>

        <button
          className={btnClass("magisk_apk")}
          onClick={() => act("magisk_apk", "install_magisk_apk")}
          title="Install Magisk App APK"
        >
          <Package /> Magisk APK
        </button>

        <button
          className={btnClass("hide_root")}
          onClick={() => act("hide_root", "hide_root", { packages: [] })}
        >
          <EyeOff /> Hide Root
        </button>

        <button
          className={btnClass("screenshot")}
          onClick={() => act("screenshot", "take_screenshot")}
        >
          <Camera /> {"Screenshot"}
        </button>

        <button
          className={btnClass("bypass")}
          onClick={() => act("bypass", "bypass_detection")}
        >
          <Shield /> Bypass Detection
        </button>
      </div>

      {adbSerial && (
        <div className="adb-info">
          <span>ADB</span>
          <code>adb -s {adbSerial} shell</code>
          <button
            className="btn-ghost btn-sm"
            style={{ marginLeft: "auto" }}
            onClick={() =>
              navigator.clipboard
                .writeText(`adb -s ${adbSerial} shell`)
                .then(() => notify("Copied ADB command", "success"))
                .catch(() => {})
            }
          >
            <Copy size={13} /> Copy
          </button>
        </div>
      )}

      {Object.entries(stateMsg).map(([key, msg]) =>
        msg && states[key] !== "idle" ? (
          <div
            key={key}
            className={`qa-msg ${states[key] === "error" ? "qa-msg-error" : "qa-msg-ok"}`}
          >
            {msg}
          </div>
        ) : null,
      )}

      {magiskResult && (
        <div className="modal-overlay" onClick={() => setMagiskResult(null)}>
          <div
            className="modal"
            onClick={(e) => e.stopPropagation()}
            style={{ maxWidth: 460 }}
          >
            <div className="modal-header">
              <h2>Magisk Root</h2>
            </div>
            <div className="modal-body">
              <pre style={{ whiteSpace: "pre-wrap", fontSize: 12 }}>
                {magiskResult}
              </pre>
            </div>
            <div className="modal-actions">
              <div />
              <button
                className="btn-primary"
                onClick={() => setMagiskResult(null)}
              >
                OK
              </button>
            </div>
          </div>
        </div>
      )}

      {gpsOpen && (
        <div className="modal-overlay" onClick={() => setGpsOpen(false)}>
          <div
            className="modal"
            onClick={(e) => e.stopPropagation()}
            style={{ maxWidth: 360 }}
          >
            <div className="modal-header">
              <h2>Set GPS Location</h2>
            </div>
            <div className="modal-body">
              <div className="field-group">
                <label>Latitude</label>
                <input
                  type="text"
                  value={gpsLat}
                  onChange={(e) => setGpsLat(e.target.value)}
                />
              </div>
              <div className="field-group">
                <label>Longitude</label>
                <input
                  type="text"
                  value={gpsLon}
                  onChange={(e) => setGpsLon(e.target.value)}
                />
              </div>
            </div>
            <div className="modal-actions">
              <button
                className="btn-secondary"
                onClick={() => setGpsOpen(false)}
              >
                {"Cancel"}
              </button>
              <button
                className="btn-primary"
                onClick={handleGps}
                disabled={states["gps"] === "loading"}
              >
                {states["gps"] === "loading" ? "Setting…" : "Apply Location"}
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
