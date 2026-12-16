import { expect, test } from "bun:test";

test("publish plan orders internal dev dependencies before their consumers", () => {
  const plan = Bun.spawnSync(["cargo", "flux", "plan", "publish", "--ordered"]);
  expect(plan.exitCode).toBe(0);
  const order = plan.stdout.toString();
  const metadata = Bun.spawnSync(["cargo", "metadata", "--no-deps", "--format-version", "1"]);
  expect(metadata.exitCode).toBe(0);
  const packages = JSON.parse(metadata.stdout.toString()).packages;
  for (const pkg of packages) {
    const current = order.indexOf(`${pkg.name}:publish [cargo]`);
    if (current < 0) continue;
    for (const dep of pkg.dependencies) {
      if (!dep.path) continue;
      const prerequisite = order.indexOf(`${dep.name}:publish [cargo]`);
      if (prerequisite < 0 || dep.name === pkg.name) continue;
      expect(prerequisite, `${dep.name} must publish before ${pkg.name}`).toBeLessThan(current);
    }
  }
});
