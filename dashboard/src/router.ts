/**
 * Hand-written hash router (`/admin/#/…`).
 *
 * M7a implements the overview view; future M7b sections are reserved in the shell
 * navigation as not yet available.
 */

export type DashboardRoute =
  | { readonly view: "overview" }
  | { readonly view: "not-found"; readonly rawPath: string };

export function parseHashRoute(hash: string): DashboardRoute {
  const cleaned = hash.startsWith("#") ? hash.slice(1) : hash;
  if (cleaned === "" || cleaned === "/" || cleaned === "/overview") {
    return { view: "overview" };
  }
  return { view: "not-found", rawPath: cleaned };
}
