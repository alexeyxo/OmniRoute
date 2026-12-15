import { redirect } from "next/navigation";

export default async function UsageRedirectPage() {
  redirect("/dashboard/logs");
}
