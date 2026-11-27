import { expect, test } from "vitest";
import { isRedirect } from "@sveltejs/kit";
import { load } from "./+page";

for (const [legacy, reference] of [
  ["O-17-元の目的", "O-17"],
  ["00000000001J3", "00000000001J3"],
]) {
  test(`legacy reference ${legacy} redirects without an Objective API read`, () => {
    const event = {
      params: { workspaceId: "team 日本", objectiveId: legacy },
      url: new URL("https://example.test/w/team/objectives/old?tab=history#post"),
      fetch: () => { throw new Error("legacy route must not fetch protected data"); },
    } as unknown as Parameters<typeof load>[0];
    try {
      load(event);
      throw new Error("redirect required");
    } catch (error) {
      expect(isRedirect(error)).toBe(true);
      expect(error).toMatchObject({
        status: 308,
        location: `/w/team%20%E6%97%A5%E6%9C%AC/tickets/${reference}?tab=history#post`,
      });
    }
  });
}
