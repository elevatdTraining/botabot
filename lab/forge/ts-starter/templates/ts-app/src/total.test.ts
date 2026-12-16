import { test, expect } from "vitest";
import { total } from "./total";

test("total adds the numbers", () => expect(total([1, 2, 3])).toBe(6));
