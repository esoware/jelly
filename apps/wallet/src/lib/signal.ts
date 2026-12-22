export interface Signal<T> {
    get: () => T
    set: (next: T) => void
    subscribe: (listener: () => void) => () => void
}

export function createSignal<T>(initial: T): Signal<T> {
    let current = initial
    const listeners = new Set<() => void>()

    return {
        get: () => current,
        set: (next) => {
            if (Object.is(next, current)) {
                return
            }
            current = next
            for (const listener of listeners) {
                listener()
            }
        },
        subscribe: (listener) => {
            listeners.add(listener)
            return () => {
                listeners.delete(listener)
            }
        },
    }
}
