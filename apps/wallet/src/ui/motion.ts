export const REDUCED_MOTION_ATTRIBUTE = "data-reduced-motion"

export function isMotionReduced(): boolean {
    return document.documentElement.hasAttribute(REDUCED_MOTION_ATTRIBUTE)
}
