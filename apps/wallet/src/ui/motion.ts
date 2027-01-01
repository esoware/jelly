export const REDUCED_MOTION_ATTRIBUTE = "data-reduced-motion"

const WINDOW_INACTIVE_ATTRIBUTE = "data-window-inactive"

export function isMotionReduced(): boolean {
    return document.documentElement.hasAttribute(REDUCED_MOTION_ATTRIBUTE)
}

export function trackWindowActivity(): void {
    window.addEventListener("blur", () => {
        document.documentElement.setAttribute(WINDOW_INACTIVE_ATTRIBUTE, "")
    })
    window.addEventListener("focus", () => {
        document.documentElement.removeAttribute(WINDOW_INACTIVE_ATTRIBUTE)
    })
}
