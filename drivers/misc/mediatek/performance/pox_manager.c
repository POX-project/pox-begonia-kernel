// SPDX-License-Identifier: GPL-2.0
/*
 * Unrooted Pox Manager support.
 *
 * Two things live here:
 *
 *  - Deciding whether an installed APK really is Pox Manager. A package name
 *    can be taken by anyone, so the APK's signing certificate is compared with
 *    the digests built into this kernel.
 *
 *  - /proc/perfmgr/pox_tune, a fixed table of runtime settings the verified
 *    app may change. Paths and limits are compiled in; a caller supplies only
 *    a setting's name and a value inside its limits.
 */

#include <linux/capability.h>
#include <linux/completion.h>
#include <linux/cred.h>
#include <linux/err.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/fs_struct.h>
#include <linux/init.h>
#include <linux/kernel.h>
#include <linux/magic.h>
#include <linux/mm.h>
#include <linux/namei.h>
#include <linux/proc_fs.h>
#include <linux/sched.h>
#include <linux/sched/task.h>
#include <linux/scatterlist.h>
#include <linux/seq_file.h>
#include <linux/slab.h>
#include <linux/string.h>
#include <linux/uaccess.h>
#include <crypto/akcipher.h>
#include <crypto/hash.h>
#include <crypto/sha.h>

#include "pox_manager.h"

/* ---- APK signature ----------------------------------------------------- */

/*
 * The kernel proves the APK itself instead of trusting that Android did: the
 * signer's certificate is a pinned one, its key signed the signed data, and
 * the signed data holds the digest of every byte outside the signing block.
 * Only RSA with SHA-256, the apksigner default for RSA keys, is accepted.
 */

#define APK_EOCD_MAGIC		0x06054b50u
#define APK_EOCD_SIZE		22
#define APK_MAX_COMMENT		0xffff
#define APK_BLOCK_MAGIC		"APK Sig Block 42"
#define APK_V2_ID		0x7109871au
#define APK_V3_ID		0xf05368c0u
#define APK_PADDING_ID		0x42726577u
#define APK_DEPENDENCY_ID	0x504b4453u
#define APK_STAMP_V1_ID		0x2b09189eu
#define APK_STAMP_V2_ID		0x6dff800du
#define APK_RSA_SHA256		0x0103u
#define APK_MAX_BLOCK		(256 * 1024)
#define APK_MAX_SIZE		(256 * 1024 * 1024)
#define APK_MAX_RSA		512
#define APK_CHUNK		(1024 * 1024)

struct apk_signer {
	const u8 *data, *cert, *key, *sig, *digest;
	u32 data_len, cert_len, key_len, sig_len;
};

static u32 get_u32(const u8 *p)
{
	return p[0] | p[1] << 8 | p[2] << 16 | (u32)p[3] << 24;
}

static u64 get_u64(const u8 *p)
{
	return get_u32(p) | (u64)get_u32(p + 4) << 32;
}

static int read_exact(struct file *f, void *buf, size_t len, loff_t pos)
{
	return kernel_read(f, buf, len, &pos) == len ? 0 : -EIO;
}

/* Step into a u32-length-prefixed field: returns its body and length. */
static const u8 *field(const u8 **p, const u8 *end, u32 *len)
{
	const u8 *body;

	if (end - *p < 4)
		return NULL;
	*len = get_u32(*p);
	if (*len > end - *p - 4)
		return NULL;
	body = *p + 4;
	*p = body + *len;
	return body;
}

/* The value tagged RSA/SHA-256 in a list of { u32 algorithm, bytes }. */
static const u8 *by_algorithm(const u8 *list, u32 list_len, u32 *len)
{
	const u8 *p = list, *end = list + list_len, *entry, *q;
	u32 entry_len;

	while ((entry = field(&p, end, &entry_len))) {
		if (entry_len < 4 || get_u32(entry) != APK_RSA_SHA256)
			continue;
		q = entry + 4;
		return field(&q, entry + entry_len, len);
	}
	return NULL;
}

/*
 * v2: signers { signer { signed data, signatures, public key
 * v3: the same, with the SDK range between signed data and signatures.
 * Signed data starts: digests, certificates.
 */
static bool parse_signer(const u8 *value, u32 value_len, bool v3,
			 struct apk_signer *s)
{
	const u8 *p = value, *signers, *signer, *end, *q;
	const u8 *digests, *certs, *sigs;
	u32 signers_len, signer_len, digests_len, certs_len, sigs_len, len;

	signers = field(&p, value + value_len, &signers_len);
	if (!signers)
		return false;
	q = signers;
	signer = field(&q, signers + signers_len, &signer_len);
	/* More than one signer is never ours. */
	if (!signer || q != signers + signers_len)
		return false;

	q = signer;
	end = signer + signer_len;
	s->data = field(&q, end, &s->data_len);
	if (!s->data)
		return false;
	if (v3) {
		if (end - q < 8)
			return false;
		q += 8;
	}
	sigs = field(&q, end, &sigs_len);
	if (!sigs)
		return false;
	s->key = field(&q, end, &s->key_len);
	if (!s->key)
		return false;
	s->sig = by_algorithm(sigs, sigs_len, &s->sig_len);
	if (!s->sig)
		return false;

	q = s->data;
	end = s->data + s->data_len;
	digests = field(&q, end, &digests_len);
	if (!digests)
		return false;
	certs = field(&q, end, &certs_len);
	if (!certs)
		return false;
	s->digest = by_algorithm(digests, digests_len, &len);
	if (!s->digest || len != SHA256_DIGEST_SIZE)
		return false;
	q = certs;
	s->cert = field(&q, certs + certs_len, &s->cert_len);
	return s->cert != NULL;
}

static int sha256(struct crypto_shash *tfm, const u8 *data, u32 len, u8 *out)
{
	SHASH_DESC_ON_STACK(desc, tfm);

	desc->tfm = tfm;
	desc->flags = 0;
	return crypto_shash_digest(desc, data, len, out);
}

static bool cert_is_pinned(struct crypto_shash *tfm, const u8 *cert, u32 len)
{
	const char *list = CONFIG_POX_MANAGER_CERT_SHA256;
	u8 digest[SHA256_DIGEST_SIZE];
	char hex[2 * SHA256_DIGEST_SIZE + 1];

	if (strlen(list) < 2 * SHA256_DIGEST_SIZE || sha256(tfm, cert, len, digest))
		return false;
	bin2hex(hex, digest, sizeof(digest));
	hex[2 * SHA256_DIGEST_SIZE] = '\0';
	return strstr(list, hex) != NULL;
}

/* One DER element with this tag: returns its body, and moves past it. */
static const u8 *der(const u8 **p, const u8 *end, u8 tag, u32 *len)
{
	const u8 *q = *p;
	u32 n;

	if (end - q < 2 || q[0] != tag)
		return NULL;
	n = q[1];
	q += 2;
	if (n & 0x80) {
		int bytes = n & 0x7f;

		if (!bytes || bytes > 2 || end - q < bytes)
			return NULL;
		for (n = 0; bytes; bytes--)
			n = n << 8 | *q++;
	}
	if (n > end - q)
		return NULL;
	*len = n;
	*p = q + n;
	return q;
}

/* The key that signed must be the one inside the pinned certificate. */
static bool key_is_in_cert(const struct apk_signer *s)
{
	u32 i;

	if (!s->key_len || s->key_len > s->cert_len)
		return false;
	for (i = 0; i <= s->cert_len - s->key_len; i++)
		if (!memcmp(s->cert + i, s->key, s->key_len))
			return true;
	return false;
}

struct rsa_wait {
	struct completion done;
	int err;
};

static void rsa_done(struct crypto_async_request *req, int err)
{
	struct rsa_wait *wait = req->data;

	if (err == -EINPROGRESS)
		return;
	wait->err = err;
	complete(&wait->done);
}

/* Did this SubjectPublicKeyInfo's RSA key sign this digest? */
static bool rsa_signed(const struct apk_signer *s, const u8 *digest)
{
	const u8 *p = s->key, *end = s->key + s->key_len;
	const u8 *spki, *bits;
	u32 spki_len, alg_len, bits_len;
	struct crypto_akcipher *tfm;
	struct akcipher_request *req = NULL;
	struct scatterlist src, dst;
	struct rsa_wait wait;
	u8 *sig = NULL, *out = NULL;
	unsigned int out_len;
	bool ok = false;
	int ret;

	spki = der(&p, end, 0x30, &spki_len);
	if (!spki)
		return false;
	p = spki;
	end = spki + spki_len;
	if (!der(&p, end, 0x30, &alg_len))
		return false;
	bits = der(&p, end, 0x03, &bits_len);
	/* No unused bits; what follows is the RSAPublicKey. */
	if (!bits || bits_len < 2 || bits[0])
		return false;
	if (!s->sig_len || s->sig_len > APK_MAX_RSA)
		return false;

	tfm = crypto_alloc_akcipher("pkcs1pad(rsa,sha256)", 0, 0);
	if (IS_ERR(tfm))
		return false;
	if (crypto_akcipher_set_pub_key(tfm, bits + 1, bits_len - 1))
		goto out;
	out_len = crypto_akcipher_maxsize(tfm);
	req = akcipher_request_alloc(tfm, GFP_KERNEL);
	sig = kmemdup(s->sig, s->sig_len, GFP_KERNEL);
	out = kmalloc(out_len, GFP_KERNEL);
	if (!req || !sig || !out)
		goto out;

	sg_init_one(&src, sig, s->sig_len);
	sg_init_one(&dst, out, out_len);
	akcipher_request_set_crypt(req, &src, &dst, s->sig_len, out_len);
	init_completion(&wait.done);
	akcipher_request_set_callback(req, CRYPTO_TFM_REQ_MAY_BACKLOG |
				      CRYPTO_TFM_REQ_MAY_SLEEP, rsa_done, &wait);
	/* Recovers the signed digest; comparing it is left to the caller. */
	ret = crypto_akcipher_verify(req);
	if (ret == -EINPROGRESS || ret == -EBUSY) {
		wait_for_completion(&wait.done);
		ret = wait.err;
	}
	ok = !ret && req->dst_len == SHA256_DIGEST_SIZE &&
	     !memcmp(out, digest, SHA256_DIGEST_SIZE);
out:
	kfree(out);
	kfree(sig);
	akcipher_request_free(req);
	crypto_free_akcipher(tfm);
	return ok;
}

/* Feed the digest of one chunk, already in buf, into the top-level hash. */
static int hash_chunk(struct shash_desc *top, const u8 *buf, u32 len)
{
	SHASH_DESC_ON_STACK(desc, top->tfm);
	u8 head[5] = { 0xa5, len, len >> 8, len >> 16, len >> 24 };
	u8 digest[SHA256_DIGEST_SIZE];

	desc->tfm = top->tfm;
	desc->flags = 0;
	return crypto_shash_init(desc) ?:
	       crypto_shash_update(desc, head, sizeof(head)) ?:
	       crypto_shash_finup(desc, buf, len, digest) ?:
	       crypto_shash_update(top, digest, sizeof(digest));
}

static int hash_range(struct shash_desc *top, struct file *f, u8 *buf,
		     loff_t pos, loff_t len)
{
	while (len > 0) {
		u32 n = min_t(loff_t, len, APK_CHUNK);

		if (read_exact(f, buf, n, pos) || hash_chunk(top, buf, n))
			return -EIO;
		pos += n;
		len -= n;
		cond_resched();
	}
	return 0;
}

/*
 * APK Signature Scheme chunked digest over the zip entries, the central
 * directory, and the end record with its directory offset set back to where
 * the signing block starts.
 */
static bool contents_match(struct crypto_shash *tfm, struct file *f,
			   loff_t size, u32 block, u32 cd, u32 eocd,
			   const u8 *expect)
{
	SHASH_DESC_ON_STACK(top, tfm);
	u32 eocd_len = size - eocd;
	u32 chunks = DIV_ROUND_UP(block, APK_CHUNK) +
		     DIV_ROUND_UP(eocd - cd, APK_CHUNK) + 1;
	u8 head[5] = { 0x5a, chunks, chunks >> 8, chunks >> 16, chunks >> 24 };
	u8 digest[SHA256_DIGEST_SIZE];
	bool ok = false;
	u8 *buf;

	buf = kvmalloc(APK_CHUNK, GFP_KERNEL);
	if (!buf)
		return false;
	top->tfm = tfm;
	top->flags = 0;
	if (crypto_shash_init(top) ||
	    crypto_shash_update(top, head, sizeof(head)) ||
	    hash_range(top, f, buf, 0, block) ||
	    hash_range(top, f, buf, cd, eocd - cd) ||
	    read_exact(f, buf, eocd_len, eocd))
		goto out;
	buf[16] = block;
	buf[17] = block >> 8;
	buf[18] = block >> 16;
	buf[19] = block >> 24;
	ok = !hash_chunk(top, buf, eocd_len) && !crypto_shash_final(top, digest) &&
	     !memcmp(digest, expect, sizeof(digest));
out:
	kvfree(buf);
	return ok;
}

/* The zip end record, found the way Android finds it. */
static int end_record(struct file *f, loff_t size, u32 *eocd, u32 *cd)
{
	size_t tail = min_t(loff_t, size, APK_EOCD_SIZE + APK_MAX_COMMENT);
	u8 *buf;
	int comment, ret = -EINVAL;

	if (tail < APK_EOCD_SIZE)
		return -EINVAL;
	buf = kvmalloc(tail, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	if (read_exact(f, buf, tail, size - tail))
		goto out;
	for (comment = 0; comment <= tail - APK_EOCD_SIZE; comment++) {
		const u8 *e = buf + tail - APK_EOCD_SIZE - comment;

		if (get_u32(e) == APK_EOCD_MAGIC &&
		    (e[20] | e[21] << 8) == comment) {
			*eocd = size - APK_EOCD_SIZE - comment;
			*cd = get_u32(e + 16);
			/* The directory must end where this record starts. */
			if (*cd <= *eocd && get_u32(e + 12) == *eocd - *cd)
				ret = 0;
			break;
		}
	}
out:
	kvfree(buf);
	return ret;
}

static bool apk_is_trusted(struct file *f, loff_t size)
{
	u8 foot[24], head[8], signed_data[SHA256_DIGEST_SIZE];
	u8 *block = NULL;
	const u8 *p, *end, *v2 = NULL, *v3 = NULL;
	u32 eocd, cd, start, v2_len = 0, v3_len = 0;
	struct crypto_shash *tfm = NULL;
	struct apk_signer signer;
	u64 block_size;
	bool ok = false;

	if (size > APK_MAX_SIZE || end_record(f, size, &eocd, &cd) || cd < 32)
		return false;
	if (read_exact(f, foot, sizeof(foot), cd - sizeof(foot)) ||
	    memcmp(foot + 8, APK_BLOCK_MAGIC, 16))
		return false;
	block_size = get_u64(foot);
	if (block_size < 24 || block_size > APK_MAX_BLOCK || block_size + 8 > cd)
		return false;
	start = cd - block_size - 8;
	if (read_exact(f, head, sizeof(head), start) ||
	    get_u64(head) != block_size)
		return false;

	block = kvmalloc(block_size - 24, GFP_KERNEL);
	if (!block || read_exact(f, block, block_size - 24, cd - block_size))
		goto out;

	p = block;
	end = block + block_size - 24;
	while (p < end) {
		u64 len;
		u32 id;

		if (end - p < 12)
			goto out;
		len = get_u64(p);
		id = get_u32(p + 8);
		if (len < 4 || len > end - p - 8)
			goto out;
		/*
		 * A scheme this kernel does not know could be the one Android
		 * believes, so anything unlisted or repeated is refused.
		 */
		if (id == APK_V2_ID && !v2) {
			v2 = p + 12;
			v2_len = len - 4;
		} else if (id == APK_V3_ID && !v3) {
			v3 = p + 12;
			v3_len = len - 4;
		} else if (id != APK_PADDING_ID && id != APK_DEPENDENCY_ID &&
			   id != APK_STAMP_V1_ID && id != APK_STAMP_V2_ID) {
			goto out;
		}
		p += 8 + len;
	}
	/* Android trusts v3 over v2, so a v3 block decides when present. */
	if (v3) {
		if (!parse_signer(v3, v3_len, true, &signer))
			goto out;
	} else if (!v2 || !parse_signer(v2, v2_len, false, &signer)) {
		goto out;
	}

	tfm = crypto_alloc_shash("sha256", 0, 0);
	if (IS_ERR(tfm)) {
		tfm = NULL;
		goto out;
	}
	ok = cert_is_pinned(tfm, signer.cert, signer.cert_len) &&
	     key_is_in_cert(&signer) &&
	     !sha256(tfm, signer.data, signer.data_len, signed_data) &&
	     rsa_signed(&signer, signed_data) &&
	     contents_match(tfm, f, size, start, cd, eocd, signer.digest);
out:
	if (tfm)
		crypto_free_shash(tfm);
	kvfree(block);
	return ok;
}

/*
 * Is apk, /data/app/[~~x/]<package>-y/base.apk, the caller's own package? The
 * data folder of a package is owned by its UID, so another app naming the
 * Manager's APK is refused here, before anything is hashed.
 */
bool pox_apk_is_callers(const char *apk)
{
	static const char prefix[] = "/data/app/";
	char data[sizeof("/data/data/") + NAME_MAX];
	const char *dir, *file, *dash;
	struct path p;
	bool own;
	int len;

	if (strncmp(apk, prefix, sizeof(prefix) - 1) || strstr(apk, ".."))
		return false;
	dir = apk + sizeof(prefix) - 1;
	if (!strncmp(dir, "~~", 2)) {
		dir = strchr(dir, '/');
		if (!dir)
			return false;
		dir++;
	}
	file = strchr(dir, '/');
	if (!file || strcmp(file, "/base.apk"))
		return false;
	dash = strnchr(dir, file - dir, '-');
	len = dash ? dash - dir : 0;
	if (len <= 0 || len > NAME_MAX)
		return false;
	snprintf(data, sizeof(data), "/data/data/%.*s", len, dir);

	/* Looked up as the caller, who always sees its own data folder. */
	if (kern_path(data, 0, &p))
		return false;
	own = d_is_dir(p.dentry) &&
	      uid_eq(d_inode(p.dentry)->i_uid, current_uid());
	path_put(&p);
	return own;
}

bool pox_apk_is_manager(const char *path)
{
	struct file *f;
	bool ok = false;

	/* Only installed apps, which nothing but the package manager can write. */
	if (strncmp(path, "/data/app/", 10) || strstr(path, ".."))
		return false;
	f = filp_open(path, O_RDONLY | O_NOFOLLOW | O_LARGEFILE, 0);
	if (IS_ERR(f))
		return false;
	if (S_ISREG(file_inode(f)->i_mode))
		ok = apk_is_trusted(f, i_size_read(file_inode(f)));
	filp_close(f, NULL);
	return ok;
}

/* ---- /proc/perfmgr/pox_tune --------------------------------------------- */

enum pox_type { POX_INT, POX_WORD };

struct pox_setting {
	const char *id;
	enum pox_type type;
	long long min, max;
	const char *words;	/* space separated, for POX_WORD */
	const char *options;	/* node listing choices, shown to the app */
	const char *nodes[3];
	/* MediaTek's power manager overrides the CPU clock nodes; write here. */
	const char *limit;
	int cluster;
};

static const struct pox_setting pox_settings[] = {
#include "pox_tune_table.h"
};

/*
 * Open a node from init's view of the filesystem, so the caller's mount
 * namespace cannot redirect it, and only on kernel-made filesystems.
 */
static struct file *open_node(const char *path, int flags)
{
	struct path root;
	struct file *f;
	unsigned long magic;

	task_lock(&init_task);
	get_fs_root(init_task.fs, &root);
	task_unlock(&init_task);
	f = file_open_root(root.dentry, root.mnt, path + 1, flags, 0);
	path_put(&root);
	if (IS_ERR(f))
		return f;
	magic = file_inode(f)->i_sb->s_magic;
	if (magic != PROC_SUPER_MAGIC && magic != SYSFS_MAGIC &&
	    magic != CGROUP_SUPER_MAGIC && magic != CGROUP2_SUPER_MAGIC) {
		filp_close(f, NULL);
		return ERR_PTR(-EPERM);
	}
	return f;
}

/* The node's first line or so, with newlines turned into spaces. */
static int read_node(const char *path, char *buf, size_t size)
{
	struct file *f = open_node(path, O_RDONLY);
	loff_t pos = 0;
	ssize_t n, i;

	if (IS_ERR(f))
		return PTR_ERR(f);
	n = kernel_read(f, buf, size - 1, &pos);
	filp_close(f, NULL);
	if (n < 0)
		return n;
	buf[n] = '\0';
	for (i = 0; i < n; i++)
		if (buf[i] == '\n' || buf[i] == '\t')
			buf[i] = ' ';
	return 0;
}

static void write_node(const char *path, const char *value)
{
	struct file *f = open_node(path, O_WRONLY);
	char line[48];
	loff_t pos = 0;
	int len;

	if (IS_ERR(f))
		return;
	len = scnprintf(line, sizeof(line), "%s\n", value);
	kernel_write(f, line, len, &pos);
	filp_close(f, NULL);
}

static bool word_listed(const char *words, const char *value)
{
	size_t len = strlen(value);
	const char *p = words;

	if (!len || strchr(value, ' '))
		return false;
	while ((p = strstr(p, value)) != NULL) {
		if ((p == words || p[-1] == ' ') && (!p[len] || p[len] == ' '))
			return true;
		p += len;
	}
	return false;
}

static bool value_allowed(const struct pox_setting *s, const char *value)
{
	long long number;

	if (s->type == POX_WORD)
		return word_listed(s->words, value);
	/* Letting go of a CPU limit. */
	if (s->limit && !strcmp(value, "-1"))
		return true;
	return !kstrtoll(value, 10, &number) &&
	       number >= s->min && number <= s->max;
}

static void apply_setting(const char *id, const char *value)
{
	int i, n;

	for (i = 0; i < ARRAY_SIZE(pox_settings); i++) {
		const struct pox_setting *s = &pox_settings[i];

		if (strcmp(s->id, id))
			continue;
		if (!value_allowed(s, value))
			return;
		if (s->limit) {
			char line[32];

			scnprintf(line, sizeof(line), "%d %s", s->cluster, value);
			write_node(s->limit, line);
			return;
		}
		for (n = 0; n < ARRAY_SIZE(s->nodes) && s->nodes[n]; n++)
			write_node(s->nodes[n], value);
		return;
	}
}

/*
 * Everything below runs file access under this one private credential, after
 * the caller check. Android's policy gives the kernel's own domain almost no
 * access to these nodes, so SELinux recognises the credential itself. Nothing
 * else can hold it, and it only ever opens the nodes in the table above.
 */
static const struct cred *pox_cred;

bool pox_is_tune_cred(const struct cred *cred)
{
	return cred && cred == READ_ONCE(pox_cred);
}

static const struct cred *become_kernel(void)
{
	return pox_cred ? override_creds(pox_cred) : NULL;
}

static int pox_tune_show(struct seq_file *m, void *v)
{
	const struct cred *old;
	char *buf;
	int i, n;

	buf = kmalloc(512, GFP_KERNEL);
	if (!buf)
		return -ENOMEM;
	old = become_kernel();
	if (!old) {
		kfree(buf);
		return -ENOMEM;
	}
	for (i = 0; i < ARRAY_SIZE(pox_settings); i++) {
		const struct pox_setting *s = &pox_settings[i];

		for (n = 0; n < ARRAY_SIZE(s->nodes) && s->nodes[n]; n++) {
			if (read_node(s->nodes[n], buf, 512))
				continue;
			seq_printf(m, "%s=%s\n", s->id, buf);
			if (s->options && !read_node(s->options, buf, 512))
				seq_printf(m, "%s?=%s\n", s->id, buf);
			break;
		}
	}
	revert_creds(old);
	kfree(buf);
	return 0;
}

static ssize_t pox_tune_write(struct file *file, const char __user *ubuf,
			      size_t count, loff_t *ppos)
{
	const struct cred *old;
	char *buf, *p, *line;

	if (!pox_caller_may_tune() || !pox_opener_may_tune(file))
		return -EPERM;
	if (count > 4096)
		return -EINVAL;
	buf = memdup_user_nul(ubuf, count);
	if (IS_ERR(buf))
		return PTR_ERR(buf);
	old = become_kernel();
	if (!old) {
		kfree(buf);
		return -ENOMEM;
	}
	p = buf;
	while ((line = strsep(&p, "\n")) != NULL) {
		char *value = strchr(line, '=');

		if (!value)
			continue;
		*value++ = '\0';
		apply_setting(strim(line), strim(value));
	}
	revert_creds(old);
	kfree(buf);
	return count;
}

static int pox_tune_open(struct inode *inode, struct file *file)
{
	if (!pox_caller_may_tune())
		return -EPERM;
	return single_open(file, pox_tune_show, NULL);
}

static const struct file_operations pox_tune_fops = {
	.owner = THIS_MODULE,
	.open = pox_tune_open,
	.read = seq_read,
	.write = pox_tune_write,
	.llseek = seq_lseek,
	.release = single_release,
};

void pox_tune_create(struct proc_dir_entry *parent)
{
	pox_cred = prepare_kernel_cred(NULL);
	/* Open to all by file mode; open and write check who is calling. */
	if (!proc_create("pox_tune", 0666, parent, &pox_tune_fops))
		pr_warn("Failed to create /proc/perfmgr/pox_tune\n");
}
