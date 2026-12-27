/**
 * Pixel-exact pointer-to-Android coordinate mapping for Display Tab & Detached Popup.
 *
 * Accounts for `object-fit: contain` letterboxing / pillarboxing so clicks always hit
 * the exact Android pixel under the cursor across all window aspect ratios, DPI scales,
 * portrait/landscape rotations, and device resolutions.
 */

export interface RectLike {
  left: number;
  top: number;
  width: number;
  height: number;
}

export interface RenderedRect {
  left: number;
  top: number;
  width: number;
  height: number;
}

export interface MappedTouchPoint {
  /** Android device X pixel in `[0, targetW - 1]`. */
  x: number;
  /** Android device Y pixel in `[0, targetH - 1]`. */
  y: number;
  /** Target Android display width in pixels. */
  w: number;
  /** Target Android display height in pixels. */
  h: number;
  /** True when the pointer landed inside the rendered phone screen (not a letterbox bar). */
  inside: boolean;
  /** Visual X offset relative to the element's left edge (for ripple feedback). */
  localX: number;
  /** Visual Y offset relative to the element's top edge (for ripple feedback). */
  localY: number;
}

/**
 * Compute the exact rectangle where an image/canvas of intrinsic size `(mediaW, mediaH)`
 * is actually painted inside a CSS box `rect` using `object-fit: contain`.
 */
export function getRenderedMediaRect(
  rect: RectLike,
  mediaW: number,
  mediaH: number,
): RenderedRect {
  const boxW = Math.max(1, rect.width);
  const boxH = Math.max(1, rect.height);
  if (mediaW <= 0 || mediaH <= 0) {
    return { left: rect.left, top: rect.top, width: boxW, height: boxH };
  }

  const mediaRatio = mediaW / mediaH;
  const boxRatio = boxW / boxH;

  // Within 0.25% aspect match, treat as exact fill (avoids sub-pixel rounding jitter).
  if (Math.abs(mediaRatio - boxRatio) <= 0.0025 * Math.max(mediaRatio, boxRatio)) {
    return { left: rect.left, top: rect.top, width: boxW, height: boxH };
  }

  if (boxRatio > mediaRatio) {
    // Pillarboxed: black bars left & right
    const renderedW = boxH * mediaRatio;
    const offsetX = (boxW - renderedW) / 2;
    return {
      left: rect.left + offsetX,
      top: rect.top,
      width: renderedW,
      height: boxH,
    };
  }

  // Letterboxed: black bars top & bottom
  const renderedH = boxW / mediaRatio;
  const offsetY = (boxH - renderedH) / 2;
  return {
    left: rect.left,
    top: rect.top + offsetY,
    width: boxW,
    height: renderedH,
  };
}

/**
 * Map a browser pointer `(clientX, clientY)` over a `<canvas>` or `<img>` element into
 * exact Android physical coordinates `[0..targetW-1, 0..targetH-1]`.
 */
export function mapClientPointToDevice(
  clientX: number,
  clientY: number,
  elementRect: RectLike,
  mediaW: number,
  mediaH: number,
  targetW: number,
  targetH: number,
): MappedTouchPoint {
  const tw = Math.max(1, Math.round(targetW));
  const th = Math.max(1, Math.round(targetH));
  const rendered = getRenderedMediaRect(
    elementRect,
    mediaW > 0 ? mediaW : tw,
    mediaH > 0 ? mediaH : th,
  );

  const relX = clientX - rendered.left;
  const relY = clientY - rendered.top;
  const inside =
    relX >= -0.5 &&
    relX <= rendered.width + 0.5 &&
    relY >= -0.5 &&
    relY <= rendered.height + 0.5;

  const normX = Math.max(0, Math.min(1, relX / Math.max(1, rendered.width)));
  const normY = Math.max(0, Math.min(1, relY / Math.max(1, rendered.height)));

  const x = Math.max(0, Math.min(tw - 1, Math.round(normX * (tw - 1))));
  const y = Math.max(0, Math.min(th - 1, Math.round(normY * (th - 1))));

  return {
    x,
    y,
    w: tw,
    h: th,
    inside,
    localX: clientX - elementRect.left,
    localY: clientY - elementRect.top,
  };
}
