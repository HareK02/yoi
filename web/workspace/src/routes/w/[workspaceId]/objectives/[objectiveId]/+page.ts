import { redirect } from "@sveltejs/kit";
import { browserUrlSuffix } from "#lib/workspace/auth/routes.ts";
import { resourceKey } from "#lib/workspace/resource-links.ts";
import type { PageLoad } from "./$types";

// 旧URLは参照だけを引き継ぐ。移行先と認可は通常Ticketのresolverが確定する。
export const load: PageLoad = ({ params, url }) => {
  redirect(
    308,
    `/w/${encodeURIComponent(params.workspaceId)}/tickets/${
      encodeURIComponent(`objective:${resourceKey(params.objectiveId)}`)
    }${browserUrlSuffix(url)}`,
  );
};
