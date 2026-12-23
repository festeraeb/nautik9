package com.festeraeb.nautik9;

import android.security.keystore.KeyGenParameterSpec;
import android.security.keystore.KeyProperties;

import java.io.File;
import java.nio.file.Files;
import java.security.KeyStore;
import java.security.SecureRandom;

import javax.crypto.Cipher;
import javax.crypto.KeyGenerator;
import javax.crypto.SecretKey;
import javax.crypto.spec.GCMParameterSpec;

/**
 * The key that seals saved mail passwords (config/mail.json). A random 32-byte data key lives in
 * files/vault_key.bin, encrypted with an AES-256-GCM key that never leaves the Android Keystore
 * (hardware-backed where the phone has it). The server process gets the data key in its
 * environment (NAUTIK9_VAULT_KEY, hex) at start; it is never written in clear.
 */
final class VaultKey {
    private static final String ALIAS = "nautik9-mail-vault";

    private VaultKey() {}

    private static SecretKey keystoreKey() throws Exception {
        KeyStore ks = KeyStore.getInstance("AndroidKeyStore");
        ks.load(null);
        if (!ks.containsAlias(ALIAS)) {
            KeyGenerator g = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore");
            g.init(new KeyGenParameterSpec.Builder(ALIAS, KeyProperties.PURPOSE_ENCRYPT | KeyProperties.PURPOSE_DECRYPT)
                    .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                    .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                    .setKeySize(256)
                    .build());
            return g.generateKey();
        }
        return (SecretKey) ks.getKey(ALIAS, null);
    }

    /** Hex of the 32-byte data key, or null when the Keystore is unavailable (the server then stores plain, as before). */
    static String hex(File filesDir) {
        try {
            File f = new File(filesDir, "vault_key.bin");
            SecretKey k = keystoreKey();
            byte[] data;
            if (f.exists()) {
                byte[] raw = Files.readAllBytes(f.toPath());
                Cipher c = Cipher.getInstance("AES/GCM/NoPadding");
                c.init(Cipher.DECRYPT_MODE, k, new GCMParameterSpec(128, raw, 0, 12));
                data = c.doFinal(raw, 12, raw.length - 12);
            } else {
                data = new byte[32];
                new SecureRandom().nextBytes(data);
                Cipher c = Cipher.getInstance("AES/GCM/NoPadding");
                c.init(Cipher.ENCRYPT_MODE, k);
                byte[] ct = c.doFinal(data);
                byte[] iv = c.getIV();
                byte[] out = new byte[iv.length + ct.length];
                System.arraycopy(iv, 0, out, 0, iv.length);
                System.arraycopy(ct, 0, out, iv.length, ct.length);
                Files.write(f.toPath(), out);
            }
            StringBuilder sb = new StringBuilder();
            for (byte b : data) sb.append(String.format("%02x", b));
            return sb.toString();
        } catch (Exception e) {
            return null;
        }
    }
}
