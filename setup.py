import setuptools

setuptools.setup(
    name="cctradekit",
    version="0.1.0+compat.52b42b12",
    description="CCTradeKit crypto exchange clients, data types and infrastructure",
    url="https://github.com/halfshade-labs/cctradekit",
    packages=setuptools.find_packages(
        include=("cctradekit", "cctradekit.*", "pytradekit", "pytradekit.*")
    ),
    python_requires=">=3.8",
    install_requires=[
        "pandas",
        "numpy",
        "requests",
        "websockets",
        "python-dotenv",
        "pymongo",
        "redis",
        "slack-sdk",
        "pytest",
        "pytest-cov",
        "pytest-mock",
        "pytest-asyncio",
        "freezegun",
        "concurrent-log-handler",
        "pycryptodome",
        "PyNaCl",
        "cryptography",
        "pytz",
        "httpx",
    ]
)
