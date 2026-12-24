import { isEditable } from "@/lib/editable.ts"

const KEYBOARD_FOCUS_ATTRIBUTE = "data-keyboard-focus"

const ARROW_KEYS = new Set(["ArrowUp", "ArrowDown", "ArrowLeft", "ArrowRight"])

function showRing(event: KeyboardEvent): void {
    const isShortcut = event.altKey || event.ctrlKey || event.metaKey
    const isNavigation =
        event.key === "Tab" || (ARROW_KEYS.has(event.key) && !isEditable(event.target))
    if (isNavigation && !isShortcut) {
        document.documentElement.setAttribute(KEYBOARD_FOCUS_ATTRIBUTE, "")
    }
}

function hideRing(): void {
    document.documentElement.removeAttribute(KEYBOARD_FOCUS_ATTRIBUTE)
}

function hideRingOnTyping(event: Event): void {
    if (event instanceof InputEvent) {
        hideRing()
    }
}

export function trackKeyboardFocus(): void {
    const options = { capture: true } as const
    window.addEventListener("keydown", showRing, options)
    window.addEventListener("pointerdown", hideRing, options)
    window.addEventListener("input", hideRingOnTyping, options)
}
