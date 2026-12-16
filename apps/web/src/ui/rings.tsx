const VERTEX_SHADER = `#version 300 es
void main() {
    vec2 corner = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);
    gl_Position = vec4(corner * 2.0 - 1.0, 0.0, 1.0);
}`

const FRAGMENT_SHADER = `#version 300 es
precision highp float;
precision highp int;

uniform vec2 size;
uniform float density;
uniform float time;
out vec4 color;

const vec3 JELLY = vec3(1.0, 0.333, 0.631);
const float GAP = 150.0;
float random(float seed) { return fract(sin(seed * 127.1) * 43758.5453); }
void main() {
    vec2 point = vec2(gl_FragCoord.x, size.y - gl_FragCoord.y) / density;
    vec2 extent = size / density;
    vec2 away = point - vec2(extent.x * 0.5, extent.y + 560.0);
    away.x *= 0.74;
    float angle = atan(abs(away.x), -away.y);
    float reach = length(away) + 12.0 * cos(angle * 5.0) * sin(time * 0.13) + 6.0 * cos(angle * 9.0) * sin(time * 0.19);
    float ring = (reach - time * 6.0) / GAP;
    float chance = random(floor(ring));
    float inward = fract(ring);
    float edge = 1.0 - smoothstep(1.0 - 1.6 / (GAP * density), 1.0, inward);
    float focus = 0.3 + 0.3 * sin(time * mix(0.07, 0.15, chance) + chance * 40.0);
    float offset = (angle - focus) / 0.42;
    float glow = exp(-offset * offset);
    float light = pow(inward, 1.8) * edge * (0.4 + 0.35 * glow) * mix(0.45, 1.0, random(floor(ring) + 9.0));
    light += 0.04 * glow;
    light *= smoothstep(extent.y, extent.y * 0.4, point.y);
    light *= smoothstep(1.0, 0.8, abs(point.x / extent.x - 0.5) * 2.0);
    float grain = fract(sin(dot(gl_FragCoord.xy, vec2(12.9898, 78.233))) * 43758.5453) - 0.5;
    float strength = clamp(light * 0.56 * (1.0 + 0.3 * grain) + grain / 255.0, 0.0, 1.0);
    color = vec4(JELLY * strength, strength);
}`

const MAX_DENSITY = 1.5

const MIN_FRAME_MS = 30

const MS_PER_SECOND = 1000

function compileProgram(gl: WebGL2RenderingContext): WebGLProgram | null {
    const program = gl.createProgram()
    for (const [kind, source] of [
        [gl.VERTEX_SHADER, VERTEX_SHADER],
        [gl.FRAGMENT_SHADER, FRAGMENT_SHADER],
    ] as const) {
        const shader = gl.createShader(kind)
        if (shader === null) {
            return null
        }
        gl.shaderSource(shader, source)
        gl.compileShader(shader)
        gl.attachShader(program, shader)
    }
    gl.linkProgram(program)
    return gl.getProgramParameter(program, gl.LINK_STATUS) === true ? program : null
}

function animate(canvas: HTMLCanvasElement, gl: WebGL2RenderingContext): (() => void) | undefined {
    const program = compileProgram(gl)
    if (program === null) {
        return undefined
    }
    gl.useProgram(program)

    const sizeUniform = gl.getUniformLocation(program, "size")
    const densityUniform = gl.getUniformLocation(program, "density")
    const timeUniform = gl.getUniformLocation(program, "time")
    const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)")
    let frame = 0
    let drawnAtMs = 0
    let isVisible = false

    function draw(nowMs: number): void {
        drawnAtMs = nowMs
        gl.uniform1f(timeUniform, reducedMotion.matches ? 0 : nowMs / MS_PER_SECOND)
        gl.drawArrays(gl.TRIANGLES, 0, 3)
    }

    function tick(nowMs: number): void {
        if (nowMs - drawnAtMs >= MIN_FRAME_MS) {
            draw(nowMs)
        }
        frame = requestAnimationFrame(tick)
    }

    function restart(): void {
        cancelAnimationFrame(frame)
        draw(performance.now())
        if (isVisible && !reducedMotion.matches) {
            frame = requestAnimationFrame(tick)
        }
    }

    const resizeObserver = new ResizeObserver(() => {
        const density = Math.min(devicePixelRatio, MAX_DENSITY)
        canvas.width = Math.round(canvas.clientWidth * density)
        canvas.height = Math.round(canvas.clientHeight * density)
        gl.viewport(0, 0, canvas.width, canvas.height)
        gl.uniform2f(sizeUniform, canvas.width, canvas.height)
        gl.uniform1f(densityUniform, canvas.width / canvas.clientWidth)
        restart()
        canvas.dataset["drawn"] = ""
    })
    const visibilityObserver = new IntersectionObserver(([entry]) => {
        isVisible = entry?.isIntersecting === true
        restart()
    })
    resizeObserver.observe(canvas)
    visibilityObserver.observe(canvas)
    reducedMotion.addEventListener("change", restart)

    return () => {
        cancelAnimationFrame(frame)
        resizeObserver.disconnect()
        visibilityObserver.disconnect()
        reducedMotion.removeEventListener("change", restart)
    }
}

function bindRings(canvas: HTMLCanvasElement): () => void {
    let stop: (() => void) | undefined

    function start(): void {
        const gl = canvas.getContext("webgl2", {
            antialias: false,
            depth: false,
            powerPreference: "low-power",
        })
        stop = gl === null ? undefined : animate(canvas, gl)
    }

    function handleLost(event: Event): void {
        event.preventDefault()
        stop?.()
        delete canvas.dataset["drawn"]
    }

    const startObserver = new IntersectionObserver(([entry]) => {
        if (entry?.isIntersecting === true) {
            startObserver.disconnect()
            start()
        }
    })
    startObserver.observe(canvas)
    canvas.addEventListener("webglcontextlost", handleLost)
    canvas.addEventListener("webglcontextrestored", start)

    return () => {
        startObserver.disconnect()
        stop?.()
        canvas.removeEventListener("webglcontextlost", handleLost)
        canvas.removeEventListener("webglcontextrestored", start)
    }
}

export function Rings() {
    return (
        <canvas
            ref={bindRings}
            className="pointer-events-none size-full opacity-0 transition-opacity duration-slow data-drawn:opacity-82 dark:data-drawn:opacity-100"
        />
    )
}
