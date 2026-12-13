// Node's native TypeScript loader does not resolve tsconfig paths in a worker.
// Register inside the new isolate before it imports the compression engine.
import { register } from "tsx/esm/api";

register();
