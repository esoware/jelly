const MIN_STRONG_CHARS = 8

const ONLY_DIGITS = /^\d+$/u

export function weakPasswordHint(password: string): string | null {
    const isWeak =
        password !== "" && (password.length < MIN_STRONG_CHARS || ONLY_DIGITS.test(password))
    return isWeak
        ? "This password is easy to guess, and it protects the keys on this device. Use at least 8 characters, and more than digits."
        : null
}
