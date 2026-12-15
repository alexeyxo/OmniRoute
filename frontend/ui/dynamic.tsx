import { lazy, Suspense } from "react";
export default function dynamic(load, options) {
  const Page = lazy(async () => {
    const module = await load();
    return { default: module.default ?? module };
  });
  return function DynamicPage(props) {
    return (
      <Suspense fallback={options?.loading?.() ?? null}>
        <Page {...props} />
      </Suspense>
    );
  };
}
