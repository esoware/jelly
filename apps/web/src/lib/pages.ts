export interface Page {
    path: string
    title: string
    description: string
}

export const HOME = {
    path: "/",
    title: "Jelly Wallet",
    description: "Jelly is a free and open source crypto wallet for Windows, macOS, and Linux.",
} as const satisfies Page

export const DOWNLOAD = {
    path: "/download/",
    title: "Jelly Wallet - Download",
    description:
        "Download Jelly, a free and open source crypto wallet, for Windows, macOS, or Linux.",
} as const satisfies Page
