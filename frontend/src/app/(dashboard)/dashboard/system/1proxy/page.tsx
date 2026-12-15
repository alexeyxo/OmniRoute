import { redirect } from "next/navigation";

export default async function OneProxyPage() {
  redirect("/dashboard/system/proxy?tab=free-pool");
}
