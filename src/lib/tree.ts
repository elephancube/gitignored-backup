// A folder tree built from flat `/`-separated paths, flattened to the rows
// that are visible for a set of expanded folders (for VirtualList).

export interface TreeNode<T> {
  name: string;
  path: string;
  /** Leaf value (files). */
  value?: T;
  children?: Map<string, TreeNode<T>>;
  files: number;
  size: number;
  /** Flagged leaves below (e.g. secrets). */
  flagged: number;
}

export interface TreeRow<T> {
  node: TreeNode<T>;
  depth: number;
  isDir: boolean;
}

export function buildTree<T>(
  items: T[],
  pathOf: (t: T) => string,
  sizeOf: (t: T) => number = () => 0,
  flagOf: (t: T) => boolean = () => false,
): TreeNode<T> {
  const root: TreeNode<T> = { name: "", path: "", children: new Map(), files: 0, size: 0, flagged: 0 };
  for (const it of items) {
    const parts = pathOf(it).split("/").filter(Boolean);
    let node = root;
    const size = sizeOf(it);
    const flag = flagOf(it) ? 1 : 0;
    node.files++;
    node.size += size;
    node.flagged += flag;
    for (let i = 0; i < parts.length; i++) {
      const last = i === parts.length - 1;
      const path = parts.slice(0, i + 1).join("/");
      node.children ??= new Map();
      let child = node.children.get(parts[i]);
      if (!child) {
        child = { name: parts[i], path, files: 0, size: 0, flagged: 0 };
        node.children.set(parts[i], child);
      }
      if (last) {
        // A file (or an empty folder entry): keep its value; a folder with
        // the same name keeps its children.
        child.value = it;
      } else {
        child.children ??= new Map();
      }
      child.files++;
      child.size += size;
      child.flagged += flag;
      node = child;
    }
  }
  return root;
}

function sorted<T>(m: Map<string, TreeNode<T>>): TreeNode<T>[] {
  return [...m.values()].sort((a, b) => {
    const da = a.children ? 0 : 1;
    const db = b.children ? 0 : 1;
    return da - db || a.name.localeCompare(b.name);
  });
}

/** Rows of the expanded part of the tree, depth first. */
export function visibleRows<T>(root: TreeNode<T>, expanded: Set<string>): TreeRow<T>[] {
  const out: TreeRow<T>[] = [];
  const walk = (n: TreeNode<T>, depth: number) => {
    if (!n.children) return;
    for (const c of sorted(n.children)) {
      const isDir = !!c.children;
      out.push({ node: c, depth, isDir });
      if (isDir && expanded.has(c.path)) walk(c, depth + 1);
    }
  };
  walk(root, 0);
  return out;
}

/** Every leaf value below a node. */
export function leaves<T>(n: TreeNode<T>): T[] {
  const out: T[] = [];
  const walk = (x: TreeNode<T>) => {
    if (x.value !== undefined) out.push(x.value);
    if (x.children) for (const c of x.children.values()) walk(c);
  };
  walk(n);
  return out;
}
