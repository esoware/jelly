import { useEffect, useState } from "react"

export function useSettled<T>(value: T, delayMs: number): T {
    const [settled, setSettled] = useState(value)
    useEffect(() => {
        const handle = setTimeout(() => {
            setSettled(value)
        }, delayMs)
        return () => {
            clearTimeout(handle)
        }
    }, [value, delayMs])
    return settled
}
