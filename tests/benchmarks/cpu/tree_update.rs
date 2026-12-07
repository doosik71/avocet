struct TreeNode {
    val: i64,
    left: Option<Box<TreeNode>>,
    right: Option<Box<TreeNode>>,
}

#[inline(never)]
fn bump_node(mut node: Box<TreeNode>, delta: i64) -> Box<TreeNode> {
    node.val += delta;
    node
}

fn main() {
    let iters = 50_000_000i64 + (std::env::args().len() as i64 - 1);
    let leaf_l = Box::new(TreeNode {
        val: 10,
        left: None,
        right: None,
    });
    let leaf_r = Box::new(TreeNode {
        val: 20,
        left: None,
        right: None,
    });
    let mut root = Box::new(TreeNode {
        val: 0,
        left: Some(leaf_l),
        right: Some(leaf_r),
    });
    let mut i = 0i64;
    while i < iters {
        let delta = (i % 7) + 1;
        root = bump_node(root, delta);
        i += 1;
    }
    println!("{}", root.val);
    let _ = (&root.left, &root.right);
}
