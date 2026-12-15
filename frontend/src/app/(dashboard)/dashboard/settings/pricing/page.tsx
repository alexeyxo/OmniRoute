import { redirect } from "next/navigation";

export default async function SettingsPricingPage() {
  redirect("/dashboard/costs/pricing");
}
