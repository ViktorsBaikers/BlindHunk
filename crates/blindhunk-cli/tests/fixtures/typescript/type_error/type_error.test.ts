test("test_type_error", () => {
  expect((null as unknown as string[]).length).toBe(0);
});
