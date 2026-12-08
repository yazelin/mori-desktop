import { describe, expect, it } from "vitest";
import { correctionProblems } from "./correctionsCheck";

describe("correctionProblems", () => {
  it("flags one word mapped to two targets", () => {
    expect(correctionProblems("- 馬當 -> Markdown\n- 馬當, 馬档 -> 米切爾\n")).toHaveLength(1);
  });

  it("allows identical repeats and regex entries with commas", () => {
    expect(correctionProblems("- A -> X\n- A -> X\n- /a{1,3}/ -> a\n說明文字\n")).toEqual([]);
  });
});
