import { queryOptions } from "@tanstack/react-query"
import type { QueryClient } from "@tanstack/react-query"

import type { AppSettings } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"

export const settingKeys = {
    root: ["settings"] as const,
}

export const settingQueries = {
    all: () =>
        queryOptions({
            queryKey: settingKeys.root,
            queryFn: () => ipc.getSettings(),
        }),
}

export function patchSettings(
    client: QueryClient,
    patch: Partial<AppSettings> | ((settings: AppSettings) => Partial<AppSettings>),
): void {
    client.setQueryData(settingQueries.all().queryKey, (current) => {
        if (current === undefined) {
            return current
        }
        return { ...current, ...(typeof patch === "function" ? patch(current) : patch) }
    })
}
