import { redirect } from "@sveltejs/kit";
import { browserUrlSuffix } from "#lib/workspace/auth/routes.ts";
import type { PageLoad } from "./$types";

export const load: PageLoad = ({ params, url }) => {
  redirect(
    308,
    `/w/${encodeURIComponent(params.workspaceId)}/tickets${browserUrlSuffix(url)}`,
  );
};
