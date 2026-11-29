// @vitest-environment happy-dom
import { expect, test } from "vitest";
import { isRedirect } from "@sveltejs/kit";
import { load } from "./+page";

for (
  const [legacy, reference] of [
    ["O-17-元の目的", "O-17"],
    ["00000000001J3", "00000000001J3"],
  ]
) {
  test(`legacy reference ${legacy} uses the migration origin before redirecting`, async () => {
    const event = {
      params: { workspaceId: "team 日本", objectiveId: legacy },
      url: new URL(
        "https://example.test/w/team/objectives/old?tab=history#post",
      ),
      parent: async () => ({}),
      fetch: async (input: unknown) => {
        expect(input).toBe(
          `/api/w/team%20%E6%97%A5%E6%9C%AC/tickets/migration-origins/objective/${reference}`,
        );
        return Response.json({ ticket_id: "canonical-ticket" });
      },
    } as unknown as Parameters<typeof load>[0];
    try {
      await load(event);
      throw new Error("redirect required");
    } catch (error) {
      if (!isRedirect(error)) throw error;
      expect(error).toMatchObject({
        status: 308,
        location:
          "/w/team%20%E6%97%A5%E6%9C%AC/tickets/canonical-ticket?tab=history#post",
      });
    }
  });
}
