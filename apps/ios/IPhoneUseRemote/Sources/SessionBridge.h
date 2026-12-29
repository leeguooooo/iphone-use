#include <stddef.h>
char *ipu_session_open(const char *bundle, const char *password);
char *ipu_session_seal(const char *payload, const char *password);
void ipu_session_free(char *value);
// tailnet/phone, built by scripts/build-tailcat.sh
char *ipu_tailcat_new_key(void);
char *ipu_tailcat_public_key(const char *private_key);
int ipu_tailcat_open(const char *address, const char *private_key, int timeout_ms);
void ipu_tailcat_close(int port);
void ipu_tailcat_free(char *value);
