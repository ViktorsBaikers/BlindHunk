import { nope } from "./module_that_does_not_exist";

test("test_unreachable", () => {
  expect(nope).toBeTruthy();
});
