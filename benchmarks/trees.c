#include <stdio.h>
#include <stdlib.h>

typedef struct Node {
    struct Node *left, *right;
} Node;

static Node *build(int depth) {
    Node *node = malloc(sizeof(Node));
    node->left = depth ? build(depth - 1) : NULL;
    node->right = depth ? build(depth - 1) : NULL;
    return node;
}

static long count(Node *node) {
    return node ? 1 + count(node->left) + count(node->right) : 0;
}

static void release(Node *node) {
    if (node) {
        release(node->left);
        release(node->right);
        free(node);
    }
}

int main(void) {
    Node *keep = build(20);
    long total = 0;
    for (int i = 0; i < 200; i++) {
        Node *tree = build(16);
        total += count(tree);
        release(tree);
    }
    printf("%ld %ld\n", total, count(keep));
}
