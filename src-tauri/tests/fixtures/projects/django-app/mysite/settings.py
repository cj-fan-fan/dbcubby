import os
from pathlib import Path

import dj_database_url

BASE_DIR = Path(__file__).resolve().parent.parent
SECRET_KEY = os.environ.get("DJANGO_SECRET_KEY", "n111_canary_django")

DATABASES = {
    "default": {
        "ENGINE": "django.db.backends.mysql",
        "NAME": os.environ.get("DB_NAME", "n111_django"),
        "USER": os.getenv("DB_USER", "n111_dj"),
        "PASSWORD": os.environ["DB_PASSWORD"],
        "HOST": os.environ.get("DB_HOST", "localhost"),
        "PORT": int(os.environ.get("DB_PORT", 3306)),
        "OPTIONS": {"stripe_key": "n111_canary_django_opt"},
    },
    "analytics": dj_database_url.config(env="ANALYTICS_DATABASE_URL"),
    "cache": {
        "ENGINE": "django.db.backends.sqlite3",
        "NAME": BASE_DIR / "cache.sqlite3",
    },
}
