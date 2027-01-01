package fixturecheck;

import java.util.Arrays;

/**
 * Semi-NCA dominators over the Hprof graph from virtual root 0. Iterative throughout (the
 * fixtures contain 100,000-long paths). Results are indexed by node.
 */
final class Dominators {
    /** Immediate dominator node, or -1 for unreachable nodes and the root. */
    final int[] idom;
    /** Number of objects in the dominator subtree (retained set size); 0 when unreachable. */
    final int[] retained;
    final int reachable;
    // Dominator tree children (CSR).
    final int[] childStart, children;

    Dominators(Hprof h) {
        int total = h.n + 1;
        int[] start = h.succStart;
        int[] succ = h.succ;

        // Predecessors (CSR).
        int[] predCount = new int[total + 1];
        for (int e : succ) predCount[e + 1]++;
        for (int i = 0; i < total; i++) predCount[i + 1] += predCount[i];
        int[] predStart = predCount.clone();
        int[] pred = new int[succ.length];
        int[] fill = Arrays.copyOf(predStart, total);
        for (int v = 0; v < total; v++) {
            for (int k = start[v]; k < start[v + 1]; k++) pred[fill[succ[k]]++] = v;
        }

        // Iterative DFS preorder.
        int[] dfn = new int[total];
        Arrays.fill(dfn, -1);
        int[] vertex = new int[total];
        int[] parent = new int[total];
        int[] stackNode = new int[total];
        int[] stackEdge = new int[total];
        int sp = 0;
        int count = 0;
        dfn[0] = count;
        vertex[count] = 0;
        parent[count] = -1;
        count++;
        stackNode[sp] = 0;
        stackEdge[sp] = start[0];
        sp++;
        while (sp > 0) {
            int v = stackNode[sp - 1];
            int k = stackEdge[sp - 1];
            if (k < start[v + 1]) {
                stackEdge[sp - 1] = k + 1;
                int w = succ[k];
                if (dfn[w] < 0) {
                    dfn[w] = count;
                    vertex[count] = w;
                    parent[count] = dfn[v];
                    count++;
                    stackNode[sp] = w;
                    stackEdge[sp] = start[w];
                    sp++;
                }
            } else {
                sp--;
            }
        }
        reachable = count - 1;

        // Semidominators (dfn space) with path compression.
        int[] semi = new int[count];
        int[] label = new int[count];
        int[] ancestor = new int[count];
        int[] dom = new int[count];
        for (int i = 0; i < count; i++) {
            semi[i] = i;
            label[i] = i;
            ancestor[i] = -1;
        }
        int[] path = new int[count];
        for (int i = count - 1; i >= 1; i--) {
            int w = vertex[i];
            for (int k = predStart[w]; k < predStart[w + 1]; k++) {
                int j = dfn[pred[k]];
                if (j < 0) continue;
                int u = eval(j, ancestor, label, semi, path);
                if (semi[u] < semi[i]) semi[i] = semi[u];
            }
            ancestor[i] = parent[i];
        }
        dom[0] = -1;
        for (int i = 1; i < count; i++) {
            int d = parent[i];
            while (d > semi[i]) d = dom[d];
            dom[i] = d;
        }

        idom = new int[total];
        Arrays.fill(idom, -1);
        retained = new int[total];
        int[] size = new int[count];
        Arrays.fill(size, 1);
        for (int i = count - 1; i >= 1; i--) size[dom[i]] += size[i];
        for (int i = 1; i < count; i++) {
            idom[vertex[i]] = vertex[dom[i]];
            retained[vertex[i]] = size[i];
        }
        retained[0] = size[0];

        childStart = new int[total + 1];
        for (int i = 1; i < count; i++) childStart[vertex[dom[i]] + 1]++;
        for (int i = 0; i < total; i++) childStart[i + 1] += childStart[i];
        children = new int[Math.max(count - 1, 0)];
        int[] cf = Arrays.copyOf(childStart, total);
        for (int i = 1; i < count; i++) children[cf[vertex[dom[i]]]++] = vertex[i];
    }

    private static int eval(int v, int[] ancestor, int[] label, int[] semi, int[] path) {
        if (ancestor[v] < 0) return v;
        int top = 0;
        int x = v;
        while (ancestor[x] >= 0 && ancestor[ancestor[x]] >= 0) {
            path[top++] = x;
            x = ancestor[x];
        }
        while (top > 0) {
            int y = path[--top];
            int a = ancestor[y];
            if (semi[label[a]] < semi[label[y]]) label[y] = label[a];
            ancestor[y] = ancestor[a];
        }
        return label[v];
    }
}
