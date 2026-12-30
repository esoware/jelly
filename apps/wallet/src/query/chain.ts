import { queryOptions } from "@tanstack/react-query"

import { ipc } from "@/ipc/client.ts"

export const chainKeys = {
    root: ["chains"] as const,
}

export const chainQueries = {
    enabled: () =>
        queryOptions({
            queryKey: [...chainKeys.root, "enabled"] as const,
            queryFn: () => ipc.listEnabledChains(),
        }),

    loading: () =>
        queryOptions({
            queryKey: [...chainKeys.root, "loading"] as const,
            queryFn: () => ipc.listLoadingChains(),
        }),

    stale: () =>
        queryOptions({
            queryKey: [...chainKeys.root, "stale"] as const,
            queryFn: () => ipc.listStaleChains(),
        }),
}
