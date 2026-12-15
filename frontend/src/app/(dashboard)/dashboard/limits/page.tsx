import { redirect } from "next/navigation";

export default async function LimitsRedirect() {
  redirect("/dashboard/quota");
}
