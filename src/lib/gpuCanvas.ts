/**
 * Zero-copy WebGL2 GPU frame presenter for Soalth Display & Popup windows.
 * Uploads RGBA8888 (`SLGR`/`SLTH`) and WebCodecs `VideoFrame` (`SLH2`) textures directly
 * onto the GPU with hardware bilinear filtering, falling back transparently to 2D Canvas
 * if WebGL2 is unavailable (e.g., headless software browsers).
 */
export class GpuFramePresenter {
  private canvas: HTMLCanvasElement;
  private gl: WebGL2RenderingContext | null = null;
  private program: WebGLProgram | null = null;
  private vbo: WebGLBuffer | null = null;
  private texture: WebGLTexture | null = null;
  private texW = 0;
  private texH = 0;

  private ctx2d: CanvasRenderingContext2D | null = null;
  private imgData: ImageData | null = null;
  private onContextLost: ((e: Event) => void) | null = null;
  private onContextRestored: (() => void) | null = null;

  constructor(canvas: HTMLCanvasElement) {
    this.canvas = canvas;
    if (!this.initWebGL2()) {
      this.init2d();
    }
  }

  private initWebGL2(): boolean {
    let gl: WebGL2RenderingContext | null = null;
    try {
      gl = this.canvas.getContext("webgl2", {
        alpha: false,
        antialias: false,
        depth: false,
        stencil: false,
        preserveDrawingBuffer: true,
        powerPreference: "default",
      }) as WebGL2RenderingContext | null;
    } catch {
      gl = null;
    }
    if (!gl) return false;

    const vsSrc = `#version 300 es
      in vec2 a_pos;
      out vec2 v_uv;
      void main() {
        gl_Position = vec4(a_pos, 0.0, 1.0);
        v_uv = vec2(a_pos.x * 0.5 + 0.5, 0.5 - a_pos.y * 0.5);
      }`;
    const fsSrc = `#version 300 es
      precision mediump float;
      uniform sampler2D u_tex;
      in vec2 v_uv;
      out vec4 outColor;
      void main() {
        outColor = texture(u_tex, v_uv);
      }`;

    const compile = (type: number, src: string): WebGLShader | null => {
      const sh = gl!.createShader(type);
      if (!sh) return null;
      gl!.shaderSource(sh, src);
      gl!.compileShader(sh);
      if (!gl!.getShaderParameter(sh, gl!.COMPILE_STATUS)) {
        gl!.deleteShader(sh);
        return null;
      }
      return sh;
    };

    const vs = compile(gl.VERTEX_SHADER, vsSrc);
    const fs = compile(gl.FRAGMENT_SHADER, fsSrc);
    if (!vs || !fs) {
      if (vs) gl.deleteShader(vs);
      if (fs) gl.deleteShader(fs);
      return false;
    }

    const prog = gl.createProgram();
    if (!prog) {
      gl.deleteShader(vs);
      gl.deleteShader(fs);
      return false;
    }
    gl.attachShader(prog, vs);
    gl.attachShader(prog, fs);
    gl.linkProgram(prog);
    gl.deleteShader(vs);
    gl.deleteShader(fs);
    if (!gl.getProgramParameter(prog, gl.LINK_STATUS)) {
      gl.deleteProgram(prog);
      return false;
    }

    const vbo = gl.createBuffer();
    const tex = gl.createTexture();
    if (!vbo || !tex) {
      if (vbo) gl.deleteBuffer(vbo);
      if (tex) gl.deleteTexture(tex);
      gl.deleteProgram(prog);
      return false;
    }

    gl.useProgram(prog);
    gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
    gl.bufferData(
      gl.ARRAY_BUFFER,
      new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]),
      gl.STATIC_DRAW,
    );
    const posLoc = gl.getAttribLocation(prog, "a_pos");
    gl.enableVertexAttribArray(posLoc);
    gl.vertexAttribPointer(posLoc, 2, gl.FLOAT, false, 0, 0);

    gl.activeTexture(gl.TEXTURE0);
    gl.bindTexture(gl.TEXTURE_2D, tex);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.pixelStorei(gl.UNPACK_ALIGNMENT, 4);

    const texLoc = gl.getUniformLocation(prog, "u_tex");
    if (texLoc) gl.uniform1i(texLoc, 0);

    if (!this.onContextLost) {
      this.onContextLost = (e: Event) => {
        e.preventDefault();
        this.gl = null;
        this.texW = 0;
        this.texH = 0;
      };
      this.canvas.addEventListener("webglcontextlost", this.onContextLost);
    }
    if (!this.onContextRestored) {
      this.onContextRestored = () => {
        this.initWebGL2();
      };
      this.canvas.addEventListener(
        "webglcontextrestored",
        this.onContextRestored,
      );
    }

    this.gl = gl;
    this.program = prog;
    this.vbo = vbo;
    this.texture = tex;
    return true;
  }

  private init2d() {
    this.ctx2d = this.canvas.getContext("2d", {
      alpha: false,
      desynchronized: true,
    });
  }

  public isGpuAccelerated(): boolean {
    return this.gl !== null;
  }

  public presentRgba(pixels: Uint8Array, w: number, h: number): void {
    if (w <= 0 || h <= 0 || pixels.byteLength !== w * h * 4) return;
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w;
      this.canvas.height = h;
      this.imgData = null;
    }

    if (this.gl && !this.gl.isContextLost()) {
      const gl = this.gl;
      gl.viewport(0, 0, w, h);
      gl.bindTexture(gl.TEXTURE_2D, this.texture);
      if (this.texW !== w || this.texH !== h) {
        this.texW = w;
        this.texH = h;
        gl.texImage2D(
          gl.TEXTURE_2D,
          0,
          gl.RGBA,
          w,
          h,
          0,
          gl.RGBA,
          gl.UNSIGNED_BYTE,
          pixels,
        );
      } else {
        gl.texSubImage2D(
          gl.TEXTURE_2D,
          0,
          0,
          0,
          w,
          h,
          gl.RGBA,
          gl.UNSIGNED_BYTE,
          pixels,
        );
      }
      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
      return;
    }

    if (!this.ctx2d) this.init2d();
    if (!this.ctx2d) return;
    if (!this.imgData || this.imgData.width !== w || this.imgData.height !== h) {
      this.imgData = this.ctx2d.createImageData(w, h);
    }
    this.imgData.data.set(pixels);
    this.ctx2d.putImageData(this.imgData, 0, 0);
  }

  public presentVideoFrame(vf: VideoFrame, w: number, h: number): void {
    if (w <= 0 || h <= 0) return;
    if (this.canvas.width !== w || this.canvas.height !== h) {
      this.canvas.width = w;
      this.canvas.height = h;
    }

    if (this.gl && !this.gl.isContextLost()) {
      const gl = this.gl;
      gl.viewport(0, 0, w, h);
      gl.bindTexture(gl.TEXTURE_2D, this.texture);
      this.texW = w;
      this.texH = h;
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, vf);
      gl.drawArrays(gl.TRIANGLE_STRIP, 0, 4);
      return;
    }

    if (!this.ctx2d) this.init2d();
    if (this.ctx2d) {
      this.ctx2d.drawImage(vf, 0, 0, w, h);
    }
  }

  public dispose(): void {
    if (this.onContextLost) {
      this.canvas.removeEventListener("webglcontextlost", this.onContextLost);
      this.onContextLost = null;
    }
    if (this.onContextRestored) {
      this.canvas.removeEventListener(
        "webglcontextrestored",
        this.onContextRestored,
      );
      this.onContextRestored = null;
    }
    if (this.gl) {
      try {
        if (this.texture) this.gl.deleteTexture(this.texture);
        if (this.vbo) this.gl.deleteBuffer(this.vbo);
        if (this.program) this.gl.deleteProgram(this.program);
      } catch {}
    }
    this.gl = null;
    this.texture = null;
    this.vbo = null;
    this.program = null;
    this.ctx2d = null;
    this.imgData = null;
    this.texW = 0;
    this.texH = 0;
  }
}
