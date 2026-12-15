// In-app navigation does not fire the browser's beforeunload event.
const guards = new Set<() => boolean>();

export function guardDashboardEdits(isDirty: () => boolean) {
  guards.add(isDirty);
  return () => {
    guards.delete(isDirty);
  };
}

export function hasDashboardEdits() {
  return [...guards].some((isDirty) => isDirty());
}

export const navigationEvent = "omniroute:navigation";
export function setNavigating(pending: boolean) {
  window.dispatchEvent(new CustomEvent(navigationEvent, { detail: pending }));
}
