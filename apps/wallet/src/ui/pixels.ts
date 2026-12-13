export function snapToDevicePixel(value: number): number {
    const ratio = window.devicePixelRatio
    return Math.round(value * ratio) / ratio
}

function centeringError(outer: number, inner: number): number {
    const offset = (outer - inner) / 2
    return snapToDevicePixel(offset) - offset
}

export function keepCenteredOnDevicePixels(element: HTMLElement): () => void {
    const parent = element.parentElement
    let box: ResizeObserverSize | undefined
    const observer = new ResizeObserver((entries) => {
        box = entries.find(({ target }) => target === element)?.borderBoxSize[0] ?? box
        if (box !== undefined && parent !== null) {
            const outer = parent.getBoundingClientRect()
            element.style.left = `${String(centeringError(outer.width, box.inlineSize))}px`
            element.style.top = `${String(centeringError(outer.height, box.blockSize))}px`
        }
    })
    observer.observe(element)
    if (parent !== null) {
        observer.observe(parent)
    }
    return () => {
        observer.disconnect()
    }
}
