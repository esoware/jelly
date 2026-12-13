import { queryOptions } from "@tanstack/react-query"

import type { ChainId } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"

export const endpointQueries = {
    list: (chain: ChainId) =>
        queryOptions({
            queryKey: ["endpoints", "list", chain] as const,
            queryFn: () => ipc.listEndpoints(chain),
        }),
}
