import { queryOptions } from "@tanstack/react-query"

import { ipc } from "@/ipc/client.ts"

export const appQueries = {
    version: () =>
        queryOptions({
            queryKey: ["app", "version"] as const,
            queryFn: () => ipc.getAppVersion(),
        }),

    dataDir: () =>
        queryOptions({
            queryKey: ["app", "data-dir"] as const,
            queryFn: () => ipc.getDataDir(),
        }),

    windowBackdrop: () =>
        queryOptions({
            queryKey: ["app", "window-backdrop"] as const,
            queryFn: () => ipc.getWindowBackdrop(),
        }),
}
