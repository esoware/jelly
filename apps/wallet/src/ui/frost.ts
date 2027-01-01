import { snapToDevicePixel } from "@/ui/pixels.ts"

const SVG_NAMESPACE = "http://www.w3.org/2000/svg"

const APP_SELECTOR = "#root"

const RADIUS_PER_SIGMA = 1.95

const EDGE_STEPS = 5

const SHADOW_REACH_PX = 48

const SETTLE_MS = 500

interface Cut {
    filter: SVGFilterElement
    key: string
}

interface Placement {
    left: number
    top: number
    scale: number
}

interface Stacked {
    surface: HTMLElement
    zIndexes: number[]
}

const surfaces = new Set<HTMLElement>()

const cuts = new Map<HTMLElement, Cut>()

const mutationObserver = new MutationObserver(wake)

const resizeObserver = new ResizeObserver(wake)

let definitions: SVGSVGElement | null = null

let filterCount = 0

let frame = 0

let settledAtMs = 0

let scaleQuery: MediaQueryList | null = null

function definitionsOf(): SVGSVGElement {
    if (definitions === null) {
        definitions = document.createElementNS(SVG_NAMESPACE, "svg")
        definitions.setAttribute("width", "0")
        definitions.setAttribute("height", "0")
        definitions.style.position = "absolute"
        document.body.append(definitions)
    }
    return definitions
}

function scaleOf(element: HTMLElement, width: number): number {
    return element.offsetWidth > 0 ? width / element.offsetWidth : 1
}

function holeOf(surface: HTMLElement, layer: Placement): string {
    const { left, top, width, height } = surface.getBoundingClientRect()
    const style = getComputedStyle(surface)
    // oxlint-disable-next-line unicorn/prefer-number-coercion -- the computed radius ends in px
    const radius = Number.parseFloat(style.borderTopLeftRadius) || 0
    const sigma = (radius * scaleOf(surface, width)) / layer.scale / RADIUS_PER_SIGMA
    const alpha = Number(style.opacity)
    const edge = `${"0 ".repeat(EDGE_STEPS)}${`${String(alpha)} `.repeat(EDGE_STEPS)}`.trim()
    return `
    <feFlood
      x="${String((snapToDevicePixel(left) - layer.left) / layer.scale)}"
      y="${String((snapToDevicePixel(top) - layer.top) / layer.scale)}"
      width="${String(snapToDevicePixel(width) / layer.scale)}"
      height="${String(snapToDevicePixel(height) / layer.scale)}"
    />
    <feGaussianBlur stdDeviation="${String(sigma)}" />
    <feComponentTransfer result="hole">
      <feFuncA type="table" tableValues="${edge}" />
    </feComponentTransfer>
    <feComposite in="frosted" in2="hole" operator="out" result="frosted" />`
}

function release(layer: HTMLElement): void {
    const cut = cuts.get(layer)
    if (cut !== undefined) {
        cuts.delete(layer)
        cut.filter.remove()
        layer.style.removeProperty("filter")
    }
}

function cutThrough(layer: HTMLElement, above: readonly HTMLElement[]): void {
    if (above.length === 0) {
        release(layer)
        return
    }
    const { left, top, width } = layer.getBoundingClientRect()
    const placement = { left, top, scale: scaleOf(layer, width) }
    const regionWidth = layer.offsetWidth + SHADOW_REACH_PX * 2
    const regionHeight = layer.offsetHeight + SHADOW_REACH_PX * 2
    const markup = `<feOffset in="SourceGraphic" result="frosted" />${above.map((surface) => holeOf(surface, placement)).join("")}`
    const key = `${String(regionWidth)} ${String(regionHeight)} ${markup}`
    let cut = cuts.get(layer)
    if (cut === undefined) {
        filterCount += 1
        const filter = document.createElementNS(SVG_NAMESPACE, "filter")
        filter.id = `frost-${String(filterCount)}`
        filter.setAttribute("filterUnits", "userSpaceOnUse")
        filter.setAttribute("x", String(-SHADOW_REACH_PX))
        filter.setAttribute("y", String(-SHADOW_REACH_PX))
        filter.setAttribute("color-interpolation-filters", "sRGB")
        definitionsOf().append(filter)
        cut = { filter, key: "" }
        cuts.set(layer, cut)
        layer.style.filter = `url(#${filter.id})`
    }
    if (cut.key !== key) {
        cut.key = key
        cut.filter.setAttribute("width", String(regionWidth))
        cut.filter.setAttribute("height", String(regionHeight))
        cut.filter.innerHTML = markup
    }
}

function zIndexesOf(surface: HTMLElement): number[] {
    const zIndexes: number[] = []
    for (let node: HTMLElement | null = surface; node !== null; node = node.parentElement) {
        const zIndex = Number(getComputedStyle(node).zIndex)
        if (!Number.isNaN(zIndex)) {
            zIndexes.unshift(zIndex)
        }
    }
    return zIndexes
}

function compareStacking(lower: Stacked, upper: Stacked): number {
    const depth = Math.max(lower.zIndexes.length, upper.zIndexes.length)
    for (let i = 0; i < depth; i += 1) {
        const difference = (lower.zIndexes[i] ?? 0) - (upper.zIndexes[i] ?? 0)
        if (difference !== 0) {
            return difference
        }
    }
    const position = lower.surface.compareDocumentPosition(upper.surface)
    return (position & Node.DOCUMENT_POSITION_FOLLOWING) === 0 ? 1 : -1
}

function paint(): void {
    const app = document.querySelector<HTMLElement>(APP_SELECTOR)
    if (app === null) {
        return
    }
    const shown: Stacked[] = []
    for (const surface of surfaces) {
        if (Number(getComputedStyle(surface).opacity) === 0) {
            release(surface)
        } else {
            shown.push({ surface, zIndexes: zIndexesOf(surface) })
        }
    }
    const stack = shown.toSorted(compareStacking).map(({ surface }) => surface)
    for (const [i, layer] of [app, ...stack].entries()) {
        cutThrough(layer, stack.slice(i))
    }
}

function tick(nowMs: number): void {
    paint()
    mutationObserver.takeRecords()
    frame = nowMs < settledAtMs ? requestAnimationFrame(tick) : 0
}

function wake(): void {
    paint()
    mutationObserver.takeRecords()
    settledAtMs = performance.now() + SETTLE_MS
    if (frame === 0) {
        frame = requestAnimationFrame(tick)
    }
}

function followScale(): void {
    scaleQuery = matchMedia(`(resolution: ${String(window.devicePixelRatio)}dppx)`)
    scaleQuery.addEventListener("change", handleScaleChange, { once: true })
}

function handleScaleChange(): void {
    followScale()
    wake()
}

export function frost(surface: HTMLDivElement): () => void {
    if (surfaces.size === 0) {
        mutationObserver.observe(document.body, { attributes: true, subtree: true })
        resizeObserver.observe(document.body)
        followScale()
    }
    surfaces.add(surface)
    resizeObserver.observe(surface)
    wake()
    return () => {
        surfaces.delete(surface)
        resizeObserver.unobserve(surface)
        release(surface)
        paint()
        if (surfaces.size === 0) {
            mutationObserver.disconnect()
            resizeObserver.disconnect()
            scaleQuery?.removeEventListener("change", handleScaleChange)
            cancelAnimationFrame(frame)
            frame = 0
        }
    }
}
