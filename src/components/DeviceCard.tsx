import { Trash2, Copy, Play, Square, Star } from "lucide-react";
import { useState } from "react";
import { androidVersion, OperationProgress } from "../workspace";

export interface Device {
  id: string;
  display_name: string;
  profile: string | null;
  fingerprint_profile: string | null;
  api_level: number;
  status: string;
  port: number;
  root_enabled: boolean;
  writable_system: boolean;
}

interface Props {
  device: Device;
  favorite?: boolean;
  progress?: OperationProgress | null;
  busy?: boolean;
  onStart: (id: string) => void;
  onStop: (id: string) => void;
  onDelete: (id: string) => void;
  onClone: (id: string) => void;
  onDropApk?: (id: string, apkPath: string) => void;
  selectMode?: boolean;
  selected?: boolean;
  isActive?: boolean;
  onSelect?: (id: string, selected: boolean) => void;
  onClick?: () => void;
}

function statusDotClass(status: string, busy?: boolean): string {
  if (busy || ["starting", "booting", "stopping"].includes(status)) return "busy";
  if (status === "running") return "running";
  if (["failed", "unresponsive", "offline"].includes(status)) return "error";
  return "";
}

export default function DeviceCard({
  device,
  favorite,
  progress,
  busy,
  onStart,
  onStop,
  onDelete,
  onClone,
  onDropApk,
  selectMode,
  selected,
  isActive,
  onSelect,
  onClick,
}: Props) {
  const isActivePort = !!device.port;
  const isBusy =
    !!busy || ["starting", "booting", "stopping"].includes(device.status);
  const [dragOver, setDragOver] = useState(false);

  const handleDragOver = (e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
    if (e.dataTransfer.types.includes("Files")) {
      e.dataTransfer.dropEffect = "copy";
    }
  };

  const handleDragEnter = (e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
    if (e.dataTransfer.types.includes("Files")) setDragOver(true);
  };

  const handleDragLeave = (e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
    if ((e.currentTarget as HTMLElement).contains(e.relatedTarget as Node))
      return;
    setDragOver(false);
  };

  const handleDrop = (e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
    setDragOver(false);
    const files = e.dataTransfer.files;
    if (files.length > 0 && onDropApk) {
      const file = files[0];
      const apkPath = (file as any).path || file.name;
      if (!("__TAURI_INTERNALS__" in window)) onDropApk(device.id, apkPath);
    }
  };

  const cardClass = [
    "device-card",
    dragOver ? "drag-over" : "",
    selectMode ? "select-mode" : "",
    selected ? "device-card-selected" : "",
    isActive && !selectMode && !selected ? "device-card-selected" : "",
  ]
    .filter(Boolean)
    .join(" ");

  return (
    <div
      data-device={device.id}
      className={cardClass}
      onDragOver={handleDragOver}
      onDragEnter={handleDragEnter}
      onDragLeave={handleDragLeave}
      onDrop={handleDrop}
      onClick={onClick}
    >
      <div className="device-card-row">
        {selectMode && (
          <input
            type="checkbox"
            className="device-checkbox"
            checked={selected || false}
            onChange={(e) => onSelect?.(device.id, e.target.checked)}
            onClick={(e) => e.stopPropagation()}
          />
        )}

        <span className={`status-dot ${statusDotClass(device.status, busy)}`} />

        <div className="device-info">
          <div className="device-name">
            {favorite && <Star className="device-fav-star" />}
            <span>{device.display_name}</span>
          </div>
          <div className="device-meta">
            {device.fingerprint_profile || device.profile || "Standard"} ·{" "}
            {androidVersion(device.api_level)}
            {device.port ? ` · :${device.port}` : ""}
          </div>
        </div>

        <div className="device-actions">
          {isActivePort ? (
            <button
              className="device-action-btn stop-btn"
              onClick={(e) => {
                e.stopPropagation();
                onStop(device.id);
              }}
              title="Stop"
            >
              <Square />
            </button>
          ) : (
            <button
              className="device-action-btn start-btn"
              disabled={isBusy}
              onClick={(e) => {
                e.stopPropagation();
                onStart(device.id);
              }}
              title="Start"
            >
              <Play />
            </button>
          )}
          <button
            className="device-action-btn"
            onClick={(e) => {
              e.stopPropagation();
              onClone(device.id);
            }}
            disabled={isActivePort || isBusy}
            title="Clone"
          >
            <Copy />
          </button>
          <button
            className="device-action-btn delete-btn"
            onClick={(e) => {
              e.stopPropagation();
              onDelete(device.id);
            }}
            disabled={isActivePort || isBusy}
            title="Delete"
          >
            <Trash2 />
          </button>
        </div>
      </div>

      {dragOver && <div className="drop-hint">Drop APK to install</div>}

      {(isBusy || (progress && progress.percent !== 100)) && (
        <div className="device-card-progress">
          <div className="progress-track">
            <div
              className={`progress-fill ${
                progress?.percent != null ? "" : "indeterminate"
              }`}
              style={
                progress?.percent != null
                  ? { width: `${progress.percent}%` }
                  : undefined
              }
            />
          </div>
        </div>
      )}
    </div>
  );
}
