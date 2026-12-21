import { retries } from "../src/retries";

test("test_none", () => {
  expect(retries(null)).toBe(3);
});

test("test_zero", () => {
  expect(retries(0)).toBeGreaterThanOrEqual(0);
  expect(retries(0)).toBeLessThanOrEqual(5);
});

test("test_one", () => {
  expect(retries(1)).toBe(1);
});

test("test_two", () => {
  expect(retries(2)).toBe(2);
});

test("test_four", () => {
  expect(retries(4)).toBe(4);
});

test("test_five", () => {
  expect(retries(5)).toBe(5);
});

test("test_nine", () => {
  expect(retries(9)).toBe(5);
});
