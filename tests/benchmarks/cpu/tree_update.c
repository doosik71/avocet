#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

typedef struct TreeNode {
    int64_t val;
    struct TreeNode* left;
    struct TreeNode* right;
} TreeNode;

static TreeNode* alloc_node(int64_t val, TreeNode* left, TreeNode* right) {
    TreeNode* n = (TreeNode*)malloc(sizeof(TreeNode));
    n->val = val;
    n->left = left;
    n->right = right;
    return n;
}

__attribute__((noinline))
static TreeNode* bump_node(TreeNode* node, int64_t delta) {
    node->val += delta;
    return node;
}

int main(int argc, char** argv) {
    (void)argv;
    int64_t iters = 50000000 + (int64_t)(argc - 1);
    TreeNode* leaf_l = alloc_node(10, NULL, NULL);
    TreeNode* leaf_r = alloc_node(20, NULL, NULL);
    TreeNode* root = alloc_node(0, leaf_l, leaf_r);
    for (int64_t i = 0; i < iters; i++) {
        int64_t delta = (i % 7) + 1;
        root = bump_node(root, delta);
    }
    printf("%lld\n", (long long)root->val);
    free(leaf_l);
    free(leaf_r);
    free(root);
    return 0;
}
